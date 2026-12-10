// Tab 1 — Updates: OS packages, kernel, drivers, firmware, desktop apps, AI CLIs, Workspace Git repos & Skills.

import St from 'gi://St';

import {
    ALIGN, add, clearBox, clip, fmtBytes, hbox, lbl, loadIcon, makeChip,
    maxLevel, statusLevel, statusShort, vbox, wrapped,
} from './widgets.js';

const SYSTEM_GROUPS = [
    {
        key: 'os-drivers',
        title: 'OS, Kernel & Drivers',
        icon: 'computer-symbolic',
        ids: ['dnf', 'akmods', 'displaylink', 'fwupd', 'needs-restarting'],
    },
    {
        key: 'desktop-apps',
        title: 'Desktop & Apps',
        icon: 'application-x-executable-symbolic',
        ids: ['flatpak-system', 'flatpak-user', 'claude-desktop', 'gnome-extensions', 'signal', 'postman', 'kitty', 'ai-tracker'],
    },
    {
        key: 'runtimes',
        title: 'Toolchains & Runtimes',
        icon: 'utilities-terminal-symbolic',
        ids: ['rustup', 'cargo-deny', 'kani', 'verus', 'nodejs', 'uv-python', 'aws-cli', 'gcloud', 'gh', 'android-sdk'],
    },
];

const AI_STACK_IDS = ['claude', 'codex', 'agy', 'antigravity-ide', 'ai-memory', 'rex', 'rex-rune'];

function formatOsName(raw) {
    if (!raw)
        return 'Fedora Linux';
    return `${raw}`.replace(/\s*\(Workstation Edition\)/i, ' · Workstation').trim();
}

function getResults(snap) {
    if (Array.isArray(snap?.results))
        return snap.results;
    if (Array.isArray(snap?.tasks))
        return snap.tasks;
    return [];
}

function nonCleanupResults(snap) {
    return getResults(snap).filter(t => t && !`${t.layer || ''}`.startsWith('cleanup') && !`${t.id || ''}`.startsWith('clean-'));
}

function totalEstimatedReclaim(snap) {
    const res = getResults(snap);
    let sum = 0;
    for (const r of res)
        sum += Number(r?.estimated_reclaim_bytes ?? r?.estimated_bytes ?? 0);
    return sum;
}

function summarizeGroup(tasksById, ids, pendingSet) {
    const present = [];
    let pendingCount = 0;
    for (const id of ids) {
        if (pendingSet.has(id))
            pendingCount++;
        const t = tasksById.get(id);
        if (t)
            present.push(t);
    }
    if (present.length === 0 && pendingCount > 0)
        return {level: 'idle', chip: 'Checking…', detail: 'Scanning targets…', items: []};
    if (present.length === 0)
        return {level: 'idle', chip: 'Idle', detail: 'Waiting for scan', items: []};

    let avail = 0;
    let failed = 0;
    let updated = 0;
    let deferred = 0;
    let activeCount = 0;
    const highlights = [];
    const versions = [];

    for (const t of present) {
        const st = t.status;
        if (st === 'SKIPPED')
            continue;
        activeCount++;
        if (st === 'FAILED') {
            failed++;
            highlights.push(`${t.name}: ${clip(t.error || 'failed', 52)}`);
        } else if (st === 'AVAILABLE' || st === 'DEFERRED') {
            if (st === 'AVAILABLE')
                avail++;
            else
                deferred++;
            const delta = t.after && t.after !== '-' && t.after !== t.before
                ? `${t.before && t.before !== '-' ? `${t.before} → ` : ''}${t.after}`
                : (t.notes?.[0] || (st === 'DEFERRED' ? 'reboot pending' : 'update ready'));
            highlights.push(`${t.name}: ${clip(delta, 56)}`);
        } else if (st === 'UPDATED') {
            updated++;
        } else if (st === 'UP_TO_DATE') {
            const rawV = (t.after && t.after !== '-') ? t.after : ((t.before && t.before !== '-') ? t.before : '');
            const tok = rawV.split(' ')[0];
            const label = t.id
                .replace('flatpak-system', 'flatpak-sys')
                .replace('flatpak-user', 'flatpak-usr')
                .replace('claude-desktop', 'claude-app')
                .replace('gnome-extensions', 'gnome-ext')
                .replace('antigravity-ide', 'agy-ide');
            if (tok && tok !== '-' && tok.length <= 18 && versions.length < 3)
                versions.push(`${label} ${tok}`);
        }
    }

    if (failed > 0) {
        return {
            level: 'bad',
            chip: `${failed} failed`,
            detail: highlights[0] || `${failed} target(s) reported errors`,
            items: highlights.slice(1, 3),
        };
    }
    if (avail > 0) {
        return {
            level: 'warn',
            chip: `${avail} update${avail === 1 ? '' : 's'}`,
            detail: highlights[0] || `${avail} update(s) ready`,
            items: highlights.slice(1, 4),
        };
    }
    if (deferred > 0) {
        return {
            level: 'warn',
            chip: 'Reboot',
            detail: highlights[0] || 'Kernel or service restart pending',
            items: highlights.slice(1, 3),
        };
    }
    if (pendingCount > 0) {
        return {
            level: 'idle',
            chip: 'Checking…',
            detail: `${activeCount} checked · ${pendingCount} remaining`,
            items: [],
        };
    }
    if (updated > 0) {
        return {
            level: 'ok',
            chip: `${updated} updated`,
            detail: versions.join(' · ') || `${activeCount} targets current`,
            items: [],
        };
    }
    return {
        level: 'ok',
        chip: 'Current',
        detail: versions.join(' · ') || `${activeCount} target${activeCount === 1 ? '' : 's'} up to date`,
        items: [],
    };
}

function summarizeGitRepos(task, pendingSet, notices) {
    if (!task) {
        return pendingSet.has('git-repos')
            ? {level: 'idle', chip: 'Syncing…', detail: 'Checking Desktop/Workspace GitHub remotes…', items: []}
            : {level: 'idle', chip: 'Idle', detail: 'Run scan to verify GitHub sync', items: []};
    }
    const dirtyNotices = (notices || []).filter(n => `${n}`.includes('Git repo '));
    const notes = Array.isArray(task.notes) ? task.notes : [];
    let level = statusLevel(task.status);
    let chip;
    if (task.status === 'AVAILABLE') {
        chip = (task.after && task.after !== '-') ? clip(task.after, 16) : 'Behind';
    } else if (task.status === 'UP_TO_DATE' && dirtyNotices.length > 0) {
        level = 'warn';
        chip = `${dirtyNotices.length} dirty`;
    } else if (task.status === 'UP_TO_DATE') {
        chip = (task.after && task.after !== '-') ? clip(task.after, 16) : 'Synced';
    } else {
        chip = statusShort(task.status);
    }
    const detail = task.error
        ? clip(task.error, 88)
        : (notes[0] ? clip(notes[0], 88) : `${task.before || ''} ${task.after || ''}`.trim() || 'All Workspace repos synced with origin');
    const items = notes.slice(1, 5).map(n => clip(n, 74));
    return {level, chip, detail, items};
}

function summarizeSkills(task, pendingSet) {
    if (!task) {
        return pendingSet.has('ai-skills')
            ? {level: 'idle', chip: 'Checking…', detail: 'Auditing Claude / Codex / Gemini skill roots…', items: []}
            : {level: 'idle', chip: 'Idle', detail: 'Run scan to verify skill roots', items: []};
    }
    const level = statusLevel(task.status);
    const notes = Array.isArray(task.notes) ? task.notes : [];
    const chip = task.status === 'UP_TO_DATE'
        ? (task.after && task.after !== '-' ? clip(task.after, 16) : 'In Sync')
        : statusShort(task.status);
    const detail = task.error
        ? clip(task.error, 88)
        : (notes[0] ? clip(notes[0], 88) : 'All 3 agent skill roots aligned');
    return {level, chip, detail, items: notes.slice(1, 3).map(n => clip(n, 74))};
}

export function createUpdatesTab({ext, launchUpdaterTerminal, triggerRefresh, scheduleFit}) {
    const actor = vbox('ac-tab-page ac-updates', {x_expand: true});

    let subView = 'system'; // 'system' | 'workspace'
    let lastSnap = null;
    let lastLoading = false;
    let lastError = null;

    // 1. Overall health banner
    const banner = hbox('ac-banner ac-level-idle', {x_expand: true, y_align: ALIGN.CENTER});
    const bannerDot = new St.Widget({style_class: 'ac-banner-dot', y_align: ALIGN.CENTER});
    const bannerText = lbl('Checking machine & workspace…', 'ac-banner-text', {x_expand: true, y_align: ALIGN.CENTER});
    const bannerPips = hbox('ac-pips', {y_align: ALIGN.CENTER});
    add(banner, bannerDot, bannerText, bannerPips);

    // 2. Host hero row (AI Tracker account-header style)
    const hero = hbox('ac-hero', {x_expand: true, y_align: ALIGN.CENTER});
    const avatar = new St.Bin({style_class: 'ac-avatar', x_align: ALIGN.CENTER, y_align: ALIGN.CENTER});
    avatar.child = loadIcon(ext, {iconFile: 'updates-tab-symbolic.svg', fallbackIcons: ['software-update-available-symbolic']}, 'ac-avatar-icon');
    const heroText = vbox('ac-hero-text', {x_expand: true, y_align: ALIGN.CENTER});
    const osLabel = lbl('Fedora Linux · Workstation', 'ac-hero-name');
    const heroMeta = hbox('ac-hero-meta', {y_align: ALIGN.CENTER});
    const hostPill = lbl('Workstation', 'ac-plan');
    const kernelLabel = lbl('Kernel —', 'ac-hero-sub');
    add(heroMeta, hostPill, kernelLabel);
    add(heroText, osLabel, heroMeta);
    const heroAction = new St.Button({
        style_class: 'ac-button ac-button-accent',
        label: 'Update All',
        can_focus: true,
        y_align: ALIGN.CENTER,
    });
    heroAction.connect('clicked', () => {
        launchUpdaterTerminal(['--cleanup', 'safe'], 'AI Control — Full System & Workspace Update');
    });
    add(hero, avatar, heroText, heroAction);

    // 3. Reboot notice (hidden unless reboot_required)
    const rebootNotice = hbox('ac-notice ac-level-warn', {x_expand: true, y_align: ALIGN.CENTER, visible: false});
    const rebootIcon = new St.Icon({icon_name: 'system-reboot-symbolic', style_class: 'ac-notice-icon', y_align: ALIGN.CENTER});
    const rebootBody = vbox('ac-notice-body', {x_expand: true});
    const rebootDetail = wrapped('A new kernel or NVIDIA driver was installed. Reboot to activate it.', 'ac-notice-text');
    add(rebootBody, lbl('Reboot Recommended', 'ac-notice-title'), rebootDetail);
    add(rebootNotice, rebootIcon, rebootBody);

    // 4. Error notice (hidden unless updater failed with no snapshot)
    const errNotice = hbox('ac-notice ac-level-bad', {x_expand: true, y_align: ALIGN.CENTER, visible: false});
    const errIcon = new St.Icon({icon_name: 'dialog-warning-symbolic', style_class: 'ac-notice-icon', y_align: ALIGN.CENTER});
    const errBody = vbox('ac-notice-body', {x_expand: true});
    const errTitle = lbl('Updater Check Failed', 'ac-notice-title');
    const errMsg = wrapped('', 'ac-notice-text');
    add(errBody, errTitle, errMsg);
    add(errNotice, errIcon, errBody);

    // 5. Compact 2-pill sub-selector (System & Apps | Workspace & AI)
    const subBar = hbox('ac-subtabs', {x_expand: true});
    const btnSys = new St.Button({
        style_class: 'ac-subtab',
        label: 'System & Apps',
        toggle_mode: true,
        checked: true,
        can_focus: true,
        x_expand: true,
    });
    const btnWs = new St.Button({
        style_class: 'ac-subtab',
        label: 'Workspace & AI',
        toggle_mode: true,
        checked: false,
        can_focus: true,
        x_expand: true,
    });
    const setSubView = view => {
        subView = view;
        btnSys.checked = view === 'system';
        btnWs.checked = view === 'workspace';
        renderBody();
        scheduleFit?.();
    };
    btnSys.connect('clicked', () => setSubView('system'));
    btnWs.connect('clicked', () => setSubView('workspace'));
    add(subBar, btnSys, btnWs);

    // 6. Card list container
    const listCard = vbox('ac-card ac-list-card', {x_expand: true});

    // 7. Quick action strip
    const actionsRow = hbox('ac-actions-row', {x_expand: true});
    const btnSyncRepos = new St.Button({
        style_class: 'ac-button',
        label: 'Sync Repos & Skills',
        can_focus: true,
        x_expand: true,
    });
    btnSyncRepos.connect('clicked', () => {
        launchUpdaterTerminal(['--only', 'git-repos,ai-skills', '--cleanup', 'none'], 'AI Control — Sync Workspace GitHub Repos & Skills');
    });
    const btnTools = new St.Button({
        style_class: 'ac-button',
        label: 'Update User Tools',
        can_focus: true,
        x_expand: true,
    });
    btnTools.connect('clicked', () => {
        launchUpdaterTerminal(['--no-sudo', '--cleanup', 'none'], 'AI Control — Update User Tools & Workspace');
    });
    const btnRecheck = new St.Button({
        style_class: 'ac-button',
        label: 'Scan',
        can_focus: true,
    });
    btnRecheck.connect('clicked', () => triggerRefresh?.(true));
    add(actionsRow, btnSyncRepos, btnTools, btnRecheck);

    add(actor, banner, hero, rebootNotice, errNotice, subBar, listCard, actionsRow);

    function buildRow(iconName, title, summary) {
        const row = hbox(`ac-row ac-level-${summary.level}`, {x_expand: true, y_align: ALIGN.START});
        const icon = new St.Icon({icon_name: iconName, style_class: 'ac-row-icon', y_align: ALIGN.START});
        const body = vbox('ac-row-text', {x_expand: true});
        const top = hbox('ac-row-top', {x_expand: true, y_align: ALIGN.CENTER});
        add(top, lbl(title, 'ac-row-name', {x_expand: true, y_align: ALIGN.CENTER}), makeChip(summary.chip, summary.level));
        add(body, top, lbl(summary.detail, 'ac-row-detail'));
        for (const extra of summary.items)
            add(body, lbl(`• ${extra}`, 'ac-row-item'));
        return add(row, icon, body);
    }

    function renderBody() {
        clearBox(listCard);
        const snap = lastSnap;
        const results = getResults(snap);
        const byId = new Map(results.map(t => [t.id, t]));
        const pendingSet = new Set(Array.isArray(snap?.pending) ? snap.pending : []);

        if (subView === 'system') {
            for (const grp of SYSTEM_GROUPS) {
                const summary = summarizeGroup(byId, grp.ids, pendingSet);
                listCard.add_child(buildRow(grp.icon, grp.title, summary));
            }
        } else {
            const gitSummary = summarizeGitRepos(byId.get('git-repos'), pendingSet, snap?.action_notices);
            listCard.add_child(buildRow('folder-remote-symbolic', 'Workspace GitHub Repos', gitSummary));

            const skillsSummary = summarizeSkills(byId.get('ai-skills'), pendingSet);
            listCard.add_child(buildRow('emblem-synchronizing-symbolic', 'Agent Skills (3 Roots)', skillsSummary));

            const aiSummary = summarizeGroup(byId, AI_STACK_IDS, pendingSet);
            listCard.add_child(buildRow('starred-symbolic', 'AI CLIs & Assistants', aiSummary));
        }
    }

    function updateSnapshot(snap, loading, err) {
        lastSnap = snap;
        lastLoading = loading;
        lastError = err;

        errNotice.visible = Boolean(err && !snap);
        if (err && !snap)
            errMsg.text = clip(err, 160);

        rebootNotice.visible = Boolean(snap?.reboot_required);
        if (snap?.reboot_required && Array.isArray(snap?.reboot_reasons) && snap.reboot_reasons.length > 0)
            rebootDetail.text = clip(snap.reboot_reasons.join('; '), 150);

        osLabel.text = formatOsName(snap?.os_name || 'Fedora Linux · Workstation');
        hostPill.text = snap?.host ? clip(snap.host, 18) : 'Workstation';
        const kern = (snap?.kernel_running || snap?.kernel || '').replace(/\.x86_64$/, '');
        kernelLabel.text = kern ? `Kernel ${clip(kern, 24)}` : 'Scanning kernel…';

        const tasks = nonCleanupResults(snap);
        const pending = Array.isArray(snap?.pending) ? snap.pending : [];
        const byId = new Map(getResults(snap).map(t => [t.id, t]));
        const pendingSet = new Set(pending);

        let avail = 0;
        let failed = 0;
        let checked = 0;
        for (const t of tasks) {
            if (t.status === 'SKIPPED')
                continue;
            checked++;
            if (t.status === 'AVAILABLE')
                avail++;
            else if (t.status === 'FAILED')
                failed++;
        }

        const estReclaim = totalEstimatedReclaim(snap);
        let bLevel = 'idle';
        let bText = 'Ready to scan updates';

        if (failed > 0) {
            bLevel = 'bad';
            bText = `${failed} check${failed === 1 ? '' : 's'} failed${avail > 0 ? ` · ${avail} update${avail === 1 ? '' : 's'}` : ''}`;
        } else if (avail > 0) {
            bLevel = 'warn';
            const reclaimTag = estReclaim >= 50 * 1024 * 1024 ? ` · ${fmtBytes(estReclaim)} cleanable` : '';
            bText = `${avail} update${avail === 1 ? '' : 's'} available${reclaimTag}`;
        } else if (loading && pending.length > 0) {
            bLevel = 'idle';
            bText = `Scanning… ${checked} checked, ${pending.length} left`;
        } else if (snap) {
            bLevel = snap.reboot_required ? 'warn' : 'ok';
            bText = snap.reboot_required
                ? 'Reboot recommended · kernel/driver updated'
                : `All ${checked} targets up to date`;
        }

        banner.style_class = `ac-banner ac-level-${bLevel}`;
        bannerText.text = bText;

        clearBox(bannerPips);
        const pipLevels = [
            summarizeGroup(byId, SYSTEM_GROUPS[0].ids, pendingSet).level,
            summarizeGroup(byId, SYSTEM_GROUPS[1].ids, pendingSet).level,
            summarizeGroup(byId, SYSTEM_GROUPS[2].ids, pendingSet).level,
            summarizeGitRepos(byId.get('git-repos'), pendingSet, snap?.action_notices).level,
            summarizeSkills(byId.get('ai-skills'), pendingSet).level,
            summarizeGroup(byId, AI_STACK_IDS, pendingSet).level,
        ];
        for (const lv of pipLevels)
            bannerPips.add_child(new St.Widget({style_class: `ac-pip ac-level-${lv}`, y_align: ALIGN.CENTER}));

        renderBody();
    }

    function getBadgeLevel(snap) {
        if (!snap)
            return 'idle';
        const tasks = nonCleanupResults(snap);
        let lv = 'ok';
        for (const t of tasks)
            lv = maxLevel(lv, statusLevel(t.status));
        if (snap.reboot_required)
            lv = maxLevel(lv, 'warn');
        return lv;
    }

    return {
        actor,
        updateSnapshot,
        getBadgeLevel,
        setSubView,
        destroy() {},
    };
}
