use crate::ctx::{RunContext, snip};
use crate::model::{Status, TaskResult, ver_cmp};
use crate::paths::SYSTEMCTL_BIN;
use regex::Regex;
use std::path::Path;
use std::sync::LazyLock;

fn cli_self_update(
    ctx: &RunContext,
    tid: &str,
    name: &str,
    binary: &Path,
    ver_args: &[&str],
    upd_args: &[&str],
    service_name: Option<&str>,
) -> TaskResult {
    if !binary.exists() {
        return TaskResult::new(tid, "ai-tools", name, Status::Skipped)
            .with_note(format!("{} not found", binary.display()));
    }
    let bin_s = binary.to_string_lossy().to_string();
    let mut ver_cmd = vec![bin_s.as_str()];
    ver_cmd.extend_from_slice(ver_args);
    let before_s = ctx
        .run(&ver_cmd, 15.0)
        .stdout
        .lines()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_string();

    if ctx.dry_run {
        let bname = binary.file_name().and_then(|n| n.to_str()).unwrap_or(tid);
        return TaskResult::new(tid, "ai-tools", name, Status::Skipped)
            .with_before_after(&before_s, &before_s)
            .with_note(format!(
                "Dry-run: native updater `{bname} {}` skipped",
                upd_args.join(" ")
            ));
    }

    let mut upd_cmd = vec![bin_s.as_str()];
    upd_cmd.extend_from_slice(upd_args);
    let up = ctx.run(&upd_cmd, 180.0);
    let after_s = ctx
        .run(&ver_cmd, 15.0)
        .stdout
        .lines()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| before_s.clone());
    if up.code != 0 && after_s == before_s {
        let err = if !up.stderr.trim().is_empty() {
            snip(&up.stderr, 200)
        } else {
            snip(&up.stdout, 200)
        };
        return TaskResult::new(tid, "ai-tools", name, Status::Failed)
            .with_before_after(&before_s, &after_s)
            .with_error(err);
    }

    let changed = after_s != before_s;
    let mut notes = Vec::new();
    if changed && let Some(svc) = service_name {
        let act = ctx.run(
            &[SYSTEMCTL_BIN, "--user", "is-active", "--quiet", svc],
            10.0,
        );
        if act.code == 0 {
            if ctx.args.restart_services {
                let _ = ctx.run(&[SYSTEMCTL_BIN, "--user", "restart", svc], 30.0);
                notes.push(format!("Restarted {svc}"));
            } else {
                ctx.add_service_restart(format!("{svc} (user)"));
                notes.push(format!(
                    "{svc} active — pass --restart-services or restart manually"
                ));
            }
        }
    }
    TaskResult::new(
        tid,
        "ai-tools",
        name,
        if changed {
            Status::Updated
        } else {
            Status::UpToDate
        },
    )
    .with_before_after(&before_s, &after_s)
    .with_notes(notes)
}

pub fn task_claude_cli(ctx: &RunContext) -> TaskResult {
    cli_self_update(
        ctx,
        "claude",
        "Claude Code CLI",
        &ctx.hp.local_bin.join("claude"),
        &["--version"],
        &["update"],
        Some("claude-remote-control.service"),
    )
}

pub fn task_codex_cli(ctx: &RunContext) -> TaskResult {
    cli_self_update(
        ctx,
        "codex",
        "Codex CLI",
        &ctx.hp.local_bin.join("codex"),
        &["--version"],
        &["update"],
        None,
    )
}

pub fn task_agy_cli(ctx: &RunContext) -> TaskResult {
    cli_self_update(
        ctx,
        "agy",
        "Antigravity CLI (agy)",
        &ctx.hp.local_bin.join("agy"),
        &["--version"],
        &["update"],
        Some("antigravity-cli-daemon.service"),
    )
}

pub fn task_ai_memory(ctx: &RunContext) -> TaskResult {
    let bin_path = ctx.hp.local_bin.join("ai-memory");
    if !bin_path.exists() {
        return TaskResult::new("ai-memory", "ai-tools", "ai-memory", Status::Skipped)
            .with_note("not installed");
    }
    let bin_s = bin_path.to_string_lossy().to_string();
    static SEMVER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\d+\.\d+\.\d+)").unwrap());
    let (cur_p, tag_res) = ctx.io_join(
        || ctx.run(&[&bin_s, "--version"], 15.0),
        || ctx.http.github_latest_tag("akitaonrails", "ai-memory"),
    );
    let installed = SEMVER_RE
        .captures(&cur_p.stdout)
        .map(|c| c[1].to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let latest = match tag_res {
        Ok(t) => t.trim_start_matches('v').to_string(),
        Err(e) => {
            return TaskResult::new("ai-memory", "ai-tools", "ai-memory", Status::Failed)
                .with_before_after(&installed, &installed)
                .with_error(e);
        }
    };
    if installed != "unknown" && !ver_cmp(&installed, &latest).is_lt() {
        return TaskResult::new("ai-memory", "ai-tools", "ai-memory", Status::UpToDate)
            .with_before_after(&installed, &installed);
    }
    if ctx.dry_run {
        return TaskResult::new("ai-memory", "ai-tools", "ai-memory", Status::Available)
            .with_before_after(&installed, &latest);
    }
    let up = ctx.run(&[&bin_s, "upgrade"], 180.0);
    if up.code != 0 {
        return TaskResult::new("ai-memory", "ai-tools", "ai-memory", Status::Failed)
            .with_before_after(&installed, &installed)
            .with_error(snip(&up.stderr, 200));
    }
    let mut notes = Vec::new();
    if ctx
        .run(
            &[
                SYSTEMCTL_BIN,
                "--user",
                "is-active",
                "--quiet",
                "ai-memory.service",
            ],
            10.0,
        )
        .code
        == 0
    {
        let _ = ctx.run(
            &[SYSTEMCTL_BIN, "--user", "restart", "ai-memory.service"],
            30.0,
        );
        notes.push("Restarted ai-memory.service".to_string());
    }
    TaskResult::new("ai-memory", "ai-tools", "ai-memory", Status::Updated)
        .with_before_after(&installed, &latest)
        .with_notes(notes)
}
