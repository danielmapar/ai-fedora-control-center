use crate::ctx::{RunContext, snip};
use crate::model::{DISABLED_SKILLS, Status, TaskResult};
use crate::paths::{BASH_BIN, HostPaths, PYTHON3_BIN};
use rayon::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

fn collect_skill_files(root: &Path, cur: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(cur) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        let name = e.file_name();
        let name_s = name.to_string_lossy();
        if name_s == "__pycache__" {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.is_dir() {
            collect_skill_files(root, &p, out);
        } else if meta.is_file()
            && !name_s.ends_with(".pyc")
            && !name_s.ends_with(".pyo")
            && let Ok(rel) = p.strip_prefix(root)
        {
            out.push(rel.to_path_buf());
        }
    }
}

fn count_skill_diffs(hp: &HostPaths) -> (usize, usize) {
    let src = hp.ai_skills_repo.join("skills");
    if !src.is_dir() {
        return (0, 0);
    }
    let mut skill_dirs: Vec<PathBuf> = fs::read_dir(&src)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|d| d.is_dir() && d.join("SKILL.md").is_file())
        .collect();
    skill_dirs.sort();

    type SkillEntry = (String, PathBuf, Vec<(PathBuf, u64)>);
    let skill_files: Vec<SkillEntry> = skill_dirs
        .par_iter()
        .map(|sk| {
            let name = sk
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            let mut rels = Vec::new();
            collect_skill_files(sk, sk, &mut rels);
            let sized = rels
                .into_iter()
                .map(|r| {
                    let sz = fs::metadata(sk.join(&r)).map(|m| m.len()).unwrap_or(0);
                    (r, sz)
                })
                .collect();
            (name, sk.clone(), sized)
        })
        .collect();

    let targets = [
        hp.home.join(".agents").join("skills"),
        hp.home.join(".claude").join("skills"),
        hp.home.join(".gemini").join("config").join("skills"),
    ];

    let drift: usize = targets
        .par_iter()
        .map(|tgt| {
            let mut local_drift = 0usize;
            for disabled in DISABLED_SKILLS {
                let dp = tgt.join(disabled);
                if fs::symlink_metadata(&dp).is_ok() {
                    local_drift += 1;
                }
            }
            local_drift
                + skill_files
                    .par_iter()
                    .filter(|(sk_name, sk_path, files)| {
                        let dst = tgt.join(sk_name);
                        if !dst.is_dir() {
                            return true;
                        }
                        for (rel, src_len) in files {
                            let df = dst.join(rel);
                            let Ok(meta) = fs::metadata(&df) else {
                                return true;
                            };
                            if !meta.is_file() || meta.len() != *src_len {
                                return true;
                            }
                            let Ok(b1) = fs::read(sk_path.join(rel)) else {
                                return true;
                            };
                            let Ok(b2) = fs::read(&df) else {
                                return true;
                            };
                            if b1 != b2 {
                                return true;
                            }
                        }
                        false
                    })
                    .count()
        })
        .sum();
    (skill_dirs.len(), drift)
}

pub fn task_ai_skills(ctx: &RunContext) -> TaskResult {
    let installer = ctx.hp.ai_skills_repo.join("scripts").join("install.py");
    if !installer.is_file() {
        return TaskResult::new("ai-skills", "code", "Agent skills sync", Status::Skipped)
            .with_note("ai-skills installer not found");
    }
    let (total, drift) = count_skill_diffs(&ctx.hp);
    if drift == 0 {
        let s = format!("{total} skills");
        return TaskResult::new("ai-skills", "code", "Agent skills sync", Status::UpToDate)
            .with_before_after(&s, &s)
            .with_note("0 diffs across Codex, Claude, and Antigravity skill roots");
    }
    if ctx.dry_run {
        return TaskResult::new("ai-skills", "code", "Agent skills sync", Status::Available)
            .with_before_after(format!("{drift} drifted"), "0 diffs")
            .with_item_count(drift)
            .with_note("Would run install.py sigtunnel-test-all-skills --agent all --update");
    }
    let inst_s = installer.to_string_lossy().to_string();
    let res = ctx.run(
        &[
            PYTHON3_BIN,
            &inst_s,
            "sigtunnel-test-all-skills",
            "--agent",
            "all",
            "--update",
        ],
        120.0,
    );
    if res.code != 0 {
        return TaskResult::new("ai-skills", "code", "Agent skills sync", Status::Failed)
            .with_error(snip(&res.stderr, 200));
    }
    let (total2, drift2) = count_skill_diffs(&ctx.hp);
    if drift2 != 0 {
        return TaskResult::new("ai-skills", "code", "Agent skills sync", Status::Failed)
            .with_before_after(format!("{drift} drifted"), format!("{drift2} drifted"))
            .with_error("Skill diffs remained after install.py");
    }
    ctx.add_notice("AI skills updated — run `/skills reload` in active agent sessions.");
    TaskResult::new("ai-skills", "code", "Agent skills sync", Status::Updated)
        .with_before_after(format!("{drift} drifted"), format!("{total2} synced"))
        .with_note("Synced all 3 agent skill directories with 0 diffs")
}

pub fn task_ai_tracker(ctx: &RunContext) -> TaskResult {
    let install_sh = ctx.hp.ai_tracker_repo.join("install.sh");
    if !install_sh.is_file() {
        return TaskResult::new(
            "ai-tracker",
            "code",
            "AI Tracker (CLI + GNOME ext)",
            Status::Skipped,
        )
        .with_note("ai-tracker repo not found");
    }
    let missing = !ctx.hp.local_bin.join("agent-usage").exists()
        || !ctx
            .hp
            .gnome_extensions
            .join("ai-tracker@danielmapar")
            .is_dir();
    if !ctx.ai_tracker_head_changed.load(Ordering::Relaxed)
        && !missing
        && !ctx.args.force_ai_tracker
    {
        return TaskResult::new(
            "ai-tracker",
            "code",
            "AI Tracker (CLI + GNOME ext)",
            Status::UpToDate,
        )
        .with_before_after("synced", "synced")
        .with_note("Repo HEAD unchanged and binaries/extension present");
    }
    if ctx.dry_run {
        return TaskResult::new(
            "ai-tracker",
            "code",
            "AI Tracker (CLI + GNOME ext)",
            Status::Available,
        )
        .with_before_after("stale/forced", "rebuilt");
    }
    let mut env = ctx.env.clone();
    let cargo = ctx.hp.cargo_bin.join("cargo");
    if cargo.exists() {
        env.insert("CARGO".to_string(), cargo.to_string_lossy().to_string());
    }
    let sh_s = install_sh.to_string_lossy().to_string();
    let res = ctx.run_with_env(
        &[BASH_BIN, &sh_s],
        &env,
        Some(&ctx.hp.ai_tracker_repo),
        600.0,
    );
    if res.code != 0 {
        return TaskResult::new(
            "ai-tracker",
            "code",
            "AI Tracker (CLI + GNOME ext)",
            Status::Failed,
        )
        .with_error(snip(&res.stderr, 200));
    }
    TaskResult::new(
        "ai-tracker",
        "code",
        "AI Tracker (CLI + GNOME ext)",
        Status::Updated,
    )
    .with_before_after("old", "rebuilt")
}
