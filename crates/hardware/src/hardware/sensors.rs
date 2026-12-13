//! Fan RPM/boost I/O, rate-limited ACPI platform profile writes, thermal sensors,
//! AC status, and competing-daemon conflict detection.

use super::sysfs::{
    read_fd_i64, read_fd_u64, read_i64, read_trimmed, read_u64, write_sysfs, write_sysfs_if_changed,
};
use super::{
    Hardware, PROFILE_BG_MAX_WRITES_PER_WINDOW, PROFILE_BG_WINDOW, PROFILE_FAIL_BACKOFF,
    PROFILE_FG_MAX_WRITES_PER_WINDOW, PROFILE_FORCE_COOLDOWN, REDISCOVER_INTERVAL, RawFanReading,
    SLOW_TIER_TTL,
};
use crate::nvml::NvmlSnapshot;
use crate::protocol::{TempReading, raw_to_pct};
use std::time::{Duration, Instant};

impl Hardware {
    pub fn read_fans_live(&mut self) -> Vec<RawFanReading> {
        let mut out = Vec::with_capacity(self.fan_meta.len());
        for m in &mut self.fan_meta {
            let rpm_opt = read_fd_u64(&mut m.input_fd, &m.input_path);
            let boost_raw = read_fd_u64(&mut m.boost_fd, &m.boost_path)
                .unwrap_or(0)
                .min(255) as u8;
            out.push(RawFanReading {
                index: m.index,
                label: m.label.clone(),
                role: m.role.clone(),
                rpm: rpm_opt.unwrap_or(0) as u32,
                rpm_ok: rpm_opt.is_some(),
                min_rpm: m.min_rpm,
                hw_max_rpm: m.hw_max_rpm,
                boost_raw,
                boost_pct: raw_to_pct(boost_raw),
            });
        }
        out
    }

    pub fn read_fans(&mut self) -> Vec<RawFanReading> {
        if let Some(ref cached) = self.tick_fans {
            return cached.clone();
        }
        let fresh = self.read_fans_live();
        self.tick_fans = Some(fresh.clone());
        fresh
    }

    pub fn set_fan_boost(&mut self, index: u8, raw: u8) -> Result<(), String> {
        let aw = self
            .aw
            .as_ref()
            .ok_or_else(|| "alienware_wmi hwmon device not found".to_string())?;
        let attr = format!("fan{index}_boost");
        if !aw.has(&attr) {
            return Err(format!("fan {index} does not expose {attr}"));
        }
        let path = aw.attr(&attr);
        let raw_s = raw.to_string();
        if write_sysfs_if_changed(&path, &raw_s, self.dry_run)? {
            self.tick_fans = None;
        }
        Ok(())
    }

    pub fn get_profile_live(&self) -> Option<String> {
        read_trimmed(&self.roots.platform_profile)
    }

    pub fn get_profile(&mut self) -> Option<String> {
        let now = Instant::now();
        if let Some((ts, ref val)) = self.cached_profile
            && now.duration_since(ts) < Duration::from_millis(2500)
        {
            return val.clone();
        }
        let val = self.get_profile_live();
        self.cached_profile = Some((now, val.clone()));
        val
    }

    pub fn get_profile_choices(&self) -> Vec<String> {
        self.cached_profile_choices.clone()
    }

    pub fn gmode_ready(&self) -> bool {
        self.cached_gmode_ready
    }

    fn record_profile_write(&mut self, now: Instant) {
        match self.profile_bg_window {
            Some((start, count)) if now.duration_since(start) < PROFILE_BG_WINDOW => {
                self.profile_bg_window = Some((start, count.saturating_add(1)));
            }
            _ => {
                self.profile_bg_window = Some((now, 1));
            }
        }
    }

    pub fn set_profile(&mut self, profile: &str) -> Result<(), String> {
        if !self.cached_profile_choices.iter().any(|c| c == profile) {
            return Err(format!("unsupported platform profile '{profile}'"));
        }
        if self.get_profile().as_deref() == Some(profile) {
            return Ok(());
        }
        let now = Instant::now();
        if self.profile_backoff_until.is_some_and(|until| now < until) {
            return Err("platform_profile in firmware failure backoff".into());
        }
        if let Some((start, count)) = self.profile_bg_window
            && now.duration_since(start) < PROFILE_BG_WINDOW
            && count >= PROFILE_FG_MAX_WRITES_PER_WINDOW
        {
            return Err("platform_profile write rate-limited (too many changes in 5s)".into());
        }
        let res = write_sysfs(&self.roots.platform_profile, profile, self.dry_run);
        self.cached_profile = None;
        self.record_profile_write(now);
        if let Err(e) = res {
            self.profile_backoff_until = Some(now + PROFILE_FAIL_BACKOFF);
            return Err(e);
        }
        if !self.dry_run {
            let actual = self.get_profile_live();
            if actual.as_deref() != Some(profile) {
                self.profile_backoff_until = Some(now + PROFILE_FAIL_BACKOFF);
                return Err(format!(
                    "firmware rejected profile '{profile}' (remained '{}')",
                    actual.unwrap_or_else(|| "unknown".into())
                ));
            }
            self.cached_profile = Some((now, actual));
        }
        self.profile_backoff_until = None;
        Ok(())
    }

    pub fn set_profile_bg(&mut self, profile: &str) -> Result<(), String> {
        if self.get_profile().as_deref() == Some(profile) {
            return Ok(());
        }
        let now = Instant::now();
        if self.profile_backoff_until.is_some_and(|until| now < until) {
            return Err("platform_profile in firmware failure backoff".into());
        }
        if let Some((start, count)) = self.profile_bg_window
            && now.duration_since(start) < PROFILE_BG_WINDOW
            && count >= PROFILE_BG_MAX_WRITES_PER_WINDOW
        {
            return Err("platform_profile background write rate-limited".into());
        }
        self.set_profile(profile)
    }

    pub fn set_profile_force(&mut self, profile: &str) -> Result<(), String> {
        if !self.cached_gmode_ready {
            return self.set_profile_bg(profile);
        }
        if !self.cached_profile_choices.iter().any(|c| c == profile) {
            return Err(format!("unsupported platform profile '{profile}'"));
        }
        let now = Instant::now();
        if self.profile_backoff_until.is_some_and(|until| now < until) {
            return Err("platform_profile in firmware failure backoff".into());
        }
        if self
            .last_profile_force_at
            .is_some_and(|t| now.duration_since(t) < PROFILE_FORCE_COOLDOWN)
            && self.get_profile().as_deref() == Some(profile)
        {
            return Ok(());
        }
        if self.get_profile().as_deref() == Some(profile) {
            let bounce = ["balanced-performance", "balanced"]
                .into_iter()
                .find(|c| *c != profile && self.cached_profile_choices.iter().any(|ch| ch == c));
            if let Some(alt) = bounce {
                let _ = write_sysfs(&self.roots.platform_profile, alt, self.dry_run);
            }
        }
        let res = write_sysfs(&self.roots.platform_profile, profile, self.dry_run);
        self.cached_profile = None;
        self.record_profile_write(now);
        self.last_profile_force_at = Some(now);
        if let Err(e) = res {
            self.profile_backoff_until = Some(now + PROFILE_FAIL_BACKOFF);
            return Err(e);
        }
        if !self.dry_run {
            let actual = self.get_profile_live();
            if actual.as_deref() != Some(profile) {
                self.profile_backoff_until = Some(now + PROFILE_FAIL_BACKOFF);
                return Err(format!(
                    "firmware rejected profile '{profile}' (remained '{}')",
                    actual.unwrap_or_else(|| "unknown".into())
                ));
            }
            self.cached_profile = Some((now, actual));
        }
        self.profile_backoff_until = None;
        Ok(())
    }

    pub fn ac_online(&mut self) -> Option<bool> {
        let now = Instant::now();
        if let Some((ts, val)) = self.cached_ac_online
            && now.duration_since(ts) < SLOW_TIER_TTL
        {
            return val;
        }
        let mut found = false;
        let mut online = false;
        for p in &self.cached_ac_online_paths {
            if let Some(v) = read_u64(p) {
                found = true;
                if v != 0 {
                    online = true;
                }
            }
        }
        let res = found.then_some(online);
        self.cached_ac_online = Some((now, res));
        res
    }

    pub fn cpu_temp_and_crit_live(&mut self) -> (Option<f32>, Option<f32>) {
        if self.cpu_temp_path.is_none() && self.last_rediscover_at.elapsed() >= REDISCOVER_INTERVAL
        {
            self.refresh_devices();
        }
        let Some(path) = self.cpu_temp_path.clone() else {
            return (None, None);
        };
        if let Some(mc) = read_fd_i64(&mut self.fd_cpu_temp, &path) {
            return (
                Some(((mc as f32) / 100.0).round() / 10.0),
                self.cached_cpu_crit_c,
            );
        }
        if self.last_rediscover_at.elapsed() >= REDISCOVER_INTERVAL {
            self.refresh_devices();
        }
        (None, None)
    }

    pub fn cpu_temp_and_crit(&mut self) -> (Option<f32>, Option<f32>) {
        if let Some(v) = self.tick_cpu_temp {
            return v;
        }
        let v = self.cpu_temp_and_crit_live();
        self.tick_cpu_temp = Some(v);
        v
    }

    pub fn read_slow_temps_live(&self) -> Vec<TempReading> {
        let mut out = Vec::with_capacity(self.cached_slow_temp_meta.len());
        for m in &self.cached_slow_temp_meta {
            if let Some(mc) = read_i64(&m.input_path) {
                out.push(TempReading {
                    label: m.label.clone(),
                    temp_c: ((mc as f32) / 100.0).round() / 10.0,
                    source: m.source.clone(),
                    crit_c: None,
                });
            }
        }
        out
    }

    pub fn read_temps(&mut self, gpu_snap: Option<&NvmlSnapshot>) -> Vec<TempReading> {
        let mut temps = Vec::with_capacity(2 + self.cached_slow_temp_meta.len());
        let (cpu_t, cpu_crit) = self.cpu_temp_and_crit();
        if let Some(t) = cpu_t {
            temps.push(TempReading {
                label: "CPU Package".into(),
                temp_c: t,
                source: if self.coretemp.is_some() {
                    "coretemp".into()
                } else {
                    "alienware_wmi".into()
                },
                crit_c: cpu_crit,
            });
        }
        if let Some(g) = gpu_snap
            && let Some(t) = g.temp_c
        {
            temps.push(TempReading {
                label: "GPU (NVIDIA)".into(),
                temp_c: t,
                source: "nvml".into(),
                crit_c: Some(96.0),
            });
        }

        let now = Instant::now();
        let slow_fresh = self
            .cached_slow_temps
            .as_ref()
            .is_some_and(|(ts, _)| now.duration_since(*ts) < SLOW_TIER_TTL);
        if !slow_fresh {
            let slow = self.read_slow_temps_live();
            self.cached_slow_temps = Some((now, slow));
        }
        if let Some((_, ref slow)) = self.cached_slow_temps {
            temps.extend(slow.iter().cloned());
        }
        temps
    }

    pub fn detect_conflicts(&mut self) -> Vec<String> {
        let now = Instant::now();
        if let Some((ts, ref list)) = self.cached_conflicts
            && now.duration_since(ts) < SLOW_TIER_TTL
        {
            return list.clone();
        }
        let mut out = Vec::new();
        if self.roots.awcc_socket.exists() {
            out.push(
                "awccd.service is active (/run/awcc/awccd.sock) and may overwrite fan/power settings. Disable with: sudo systemctl disable --now awccd.service"
                    .to_string(),
            );
        }
        if self.roots.legacy_fan_socket.exists() {
            out.push(
                "Legacy ai-fan-controld.service is active. Disable with: sudo systemctl disable --now ai-fan-controld.service"
                    .to_string(),
            );
        }
        self.cached_conflicts = Some((now, out.clone()));
        out
    }
}
