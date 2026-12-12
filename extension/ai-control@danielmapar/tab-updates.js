// AI Fedora Control Center — Tab 1: Updates (calm, zero-flicker in-place 4-category view).

import Clutter from 'gi://Clutter';
import St from 'gi://St';

import {
    ALIGN, add, clip, hbox, lbl, makeChip, makeDrawer, maxLevel, statusLevel,
    statusShort, vbox, wrapped,
} from './widgets.js';

const CATEGORIES = [
    {
        id: 'system',
        title: 'System & Drivers',
        icon: 'computer-symbolic',
        match: t => ['system', 'drivers'].includes(t.layer) && t.id !== 'needs-restarting',
    },
    {
        id: 'apps',
        title: 'Apps & Runtimes',
        icon: 'system-software-install-symbolic',
        match: t => ['apps-rpm', 'apps-manual', 'flatpak', 'desktop', 'runtimes', 'clis'].includes(t.layer),
    },
    {
        id: 'repos',
        title: 'Git Repositories',
        icon: 'folder-remote-symbolic',
        match: t => t.id === 'git-repos',
    },
    {
        id: 'ai',
        title: 'AI Tools & Skills',
        icon: 'applications-science-symbolic',
        match: t => t.layer === 'ai-tools' || t.id === 'ai-skills' || t.id === 'ai-tracker',
    },
];

function shortOs(osName) {
    if (!osName)
        return 'Fedora Workstation';
    return osName
        .replace(/^Fedora Linux\s+(\d+).*/i, 'Fedora $1')
        .replace(/\s*\(Workstation Edition\)/i, '');
}

function shortKernel(k) {
    if (!k)
        return '';
    return k.replace(/\.x86_64$/, '').replace(/\.fc\d+$/, '');
}

function isCleanupLayer(layer) {
    return typeof layer === 'string' && layer.startsWith('cleanup-');
}

function setChip(chip, text, level) {
    chip.style_class = `ac-chip ac-level-${level}`;
    const kids = chip.get_children();
    if (kids[1])
        kids[1].text = text;
}

export function createUpdatesTab({launchUpdaterTerminal, scheduleFit}) {
    const page = vbox('ac-tab-page ac-updates', {x_expand: true});

    // 1. Unified Summary Hero Card
    const heroCard = vbox('ac-card ac-upd-hero', {x_expand: true});
    const heroTop = hbox('ac-upd-hero-top', {x_expand: true, y_align: ALIGN.CENTER});
    const statusDot = new St.Widget({style_class: 'ac-banner-dot', y_align: ALIGN.CENTER});
    const heroText = vbox('ac-upd-hero-text', {x_expand: true, y_align: ALIGN.CENTER});
    const heroTitle = lbl('Ready to check updates', 'ac-upd-title', {x_expand: true});
    const heroSub = lbl('Fedora Workstation', 'ac-upd-sub', {x_expand: true});
    add(heroText, heroTitle, heroSub);

    const updateAllBtn = new St.Button({
        label: 'Update All',
        style_class: 'ac-button ac-button-accent',
        can_focus: true,
        y_align: ALIGN.CENTER,
    });
    updateAllBtn.connect('clicked', () =>
        launchUpdaterTerminal(['--cleanup', 'none'], 'AI Control — Update All'));

    add(heroTop, statusDot, heroText, updateAllBtn);
    heroCard.add_child(heroTop);
    page.add_child(heroCard);

    // 2. Conditional Notice Banner (reboot / error / sudo note — hidden when clean)
    const noticeCard = hbox('ac-notice ac-level-warn', {x_expand: true, visible: false});
    const noticeIcon = new St.Icon({
        icon_name: 'dialog-warning-symbolic',
        style_class: 'ac-notice-icon',
        y_align: ALIGN.START,
    });
    const noticeBody = vbox('ac-notice-body', {x_expand: true});
    const noticeTitle = lbl('', 'ac-notice-title', {x_expand: true});
    const noticeText = wrapped('', 'ac-notice-text', {x_expand: true});
    add(noticeBody, noticeTitle, noticeText);
    add(noticeCard, noticeIcon, noticeBody);
    page.add_child(noticeCard);

    // 3. 4 Click-to-Expand Category Rows (in-place updates, zero clearBox churn!)
    const listCard = vbox('ac-card ac-list-card', {x_expand: true});
    const catRows = new Map();

    for (const cat of CATEGORIES) {
        let expanded = false;
        const wrap = vbox('ac-cat-wrap', {x_expand: true});

        const rowBtn = new St.Button({
            style_class: 'ac-cat-row-btn',
            can_focus: true,
            x_expand: true,
        });
        const row = hbox('ac-row ac-cat-row', {x_expand: true, y_align: ALIGN.CENTER});
        const icon = new St.Icon({icon_name: cat.icon, style_class: 'ac-row-icon', y_align: ALIGN.CENTER});
        const textBox = vbox('ac-row-text', {x_expand: true});
        const titleLbl = lbl(cat.title, 'ac-row-name', {x_expand: true});
        const detailLbl = lbl('Not checked yet', 'ac-row-detail', {x_expand: true});
        add(textBox, titleLbl, detailLbl);

        const chip = makeChip('Pending', 'idle');
        const chev = lbl('▸', 'ac-cat-chev', {y_align: ALIGN.CENTER});
        add(row, icon, textBox, chip, chev);
        rowBtn.set_child(row);

        const itemsBox = vbox('ac-cat-items', {x_expand: true, visible: false});
        const itemLines = [];
        for (let i = 0; i < 6; i++) {
            const line = lbl('', 'ac-row-item', {x_expand: true, visible: false});
            itemLines.push(line);
            itemsBox.add_child(line);
        }

        rowBtn.connect('clicked', () => {
            expanded = !expanded;
            chev.text = expanded ? '▾' : '▸';
            itemsBox.visible = expanded;
            scheduleFit?.();
        });

        add(wrap, rowBtn, itemsBox);
        listCard.add_child(wrap);
        catRows.set(cat.id, {
            cat, wrap, row, detailLbl, chip, chev, itemsBox, itemLines,
            isExpanded: () => expanded,
        });
    }
    page.add_child(listCard);

    // 4. Collapsed "More Actions" Drawer
    const moreDrawer = makeDrawer('More Actions', {
        summary: 'Sync · User-only',
        onToggle: () => scheduleFit?.(),
    });
    const moreRow = hbox('ac-actions-row', {x_expand: true});
    const syncBtn = new St.Button({
        label: 'Sync Repos & Skills',
        style_class: 'ac-button',
        can_focus: true,
        x_expand: true,
    });
    syncBtn.connect('clicked', () =>
        launchUpdaterTerminal(['--only', 'git-repos,ai-skills', '--cleanup', 'none'], 'AI Control — Sync Repos & Skills'));

    const userBtn = new St.Button({
        label: 'Update User Tools',
        style_class: 'ac-button',
        can_focus: true,
        x_expand: true,
    });
    userBtn.connect('clicked', () =>
        launchUpdaterTerminal(['--no-sudo', '--cleanup', 'none'], 'AI Control — Update User Tools'));

    add(moreRow, syncBtn, userBtn);
    moreDrawer.body.add_child(moreRow);
    page.add_child(moreDrawer.box);

    // -------------------------------------------------------------------------
    // Update Logic (pure in-place text/class mutations — zero actor destruction)
    // -------------------------------------------------------------------------
    function summarizeCategory(cat, tasks, pendingCount) {
        if (tasks.length === 0) {
            return {
                level: 'idle',
                chipText: pendingCount > 0 ? 'Checking' : 'Idle',
                detail: pendingCount > 0 ? 'Checking…' : 'Waiting for first check',
                lines: [],
            };
        }
        const failed = tasks.filter(t => t.status === 'FAILED');
        const avail = tasks.filter(t => t.status === 'AVAILABLE' || t.status === 'PARTIAL');
        const deferred = tasks.filter(t => t.status === 'DEFERRED');
        const level = failed.length > 0 ? 'bad'
            : (avail.length > 0 || deferred.length > 0) ? 'warn' : 'ok';

        let chipText = 'Current';
        if (failed.length > 0)
            chipText = `${failed.length} failed`;
        else if (avail.length > 0)
            chipText = avail.length === 1 ? '1 update' : `${avail.length} updates`;
        else if (deferred.length > 0)
            chipText = 'Reboot';

        // Build concise plain-English summary line
        let detail = `${tasks.length} checked · all current`;
        if (cat.id === 'repos') {
            const t = tasks[0];
            if (failed.length > 0)
                detail = clip(t.error || 'Repository check failed', 68);
            else if (t.after && t.after !== '-')
                detail = clip(`${t.before !== '-' ? `${t.before} · ` : ''}${t.after}`, 68);
            else if (t.notes?.[0])
                detail = clip(t.notes[0], 68);
        } else if (failed.length > 0) {
            detail = clip(`${failed[0].name}: ${failed[0].error || 'failed'}`, 68);
        } else if (avail.length > 0) {
            const names = avail.slice(0, 2).map(t => t.name).join(', ');
            detail = avail.length > 2 ? `${names} +${avail.length - 2} more` : names;
        } else if (cat.id === 'ai') {
            const sk = tasks.find(t => t.id === 'ai-skills');
            const skNote = sk?.before && sk.before !== '-' ? ` · ${sk.before}` : '';
            detail = `${tasks.length} tools checked${skNote}`;
        }

        // Build up to 6 expanded detail lines (prioritize failed, then available, then notes)
        const lines = [];
        const ordered = [
            ...failed,
            ...avail,
            ...deferred,
            ...tasks.filter(t => !failed.includes(t) && !avail.includes(t) && !deferred.includes(t)),
        ];
        if (cat.id === 'repos' && tasks[0]?.notes?.length > 0) {
            for (const note of tasks[0].notes.slice(0, 6))
                lines.push(`• ${clip(note, 72)}`);
        } else {
            for (const t of ordered.slice(0, 6)) {
                const ver = t.before && t.before !== '-' && t.after && t.after !== '-' && t.before !== t.after
                    ? `${t.before} → ${t.after}`
                    : (t.after && t.after !== '-' ? t.after : statusShort(t.status));
                const err = t.error ? ` — ${clip(t.error, 38)}` : '';
                lines.push(`• ${t.name}: ${ver}${err}`);
            }
        }

        return {level, chipText, detail, lines};
    }

    function updateSnapshot(snap, loading, errorMsg) {
        const allTasks = snap?.results || snap?.tasks || [];
        const nonClean = allTasks.filter(t => !isCleanupLayer(t.layer));
        const pending = snap?.pending || [];
        const done = allTasks.length;
        const total = done + pending.length;

        const failed = nonClean.filter(t => t.status === 'FAILED');
        const avail = nonClean.filter(t => t.status === 'AVAILABLE' || t.status === 'PARTIAL');

        let heroLv = 'idle';
        let title = 'Ready to check updates';
        if (errorMsg && !snap) {
            heroLv = 'bad';
            title = 'Update check failed';
        } else if (loading) {
            heroLv = 'cyan';
            title = total > 0 ? `Checking updates (${done}/${total})…` : 'Checking updates…';
        } else if (failed.length > 0) {
            heroLv = 'bad';
            title = `${failed.length} check${failed.length === 1 ? '' : 's'} failed`;
        } else if (avail.length > 0) {
            heroLv = 'warn';
            title = `${avail.length} update${avail.length === 1 ? '' : 's'} ready`;
        } else if (snap?.reboot_required) {
            heroLv = 'warn';
            title = 'Reboot recommended';
        } else if (nonClean.length > 0) {
            heroLv = 'ok';
            title = 'All up to date';
        }

        heroCard.style_class = `ac-card ac-upd-hero ac-level-${heroLv}`;
        statusDot.style_class = 'ac-banner-dot';
        heroTitle.text = title;

        const osStr = shortOs(snap?.os_name);
        const kernStr = shortKernel(snap?.kernel_running);
        heroSub.text = kernStr ? `${osStr} · Kernel ${kernStr}` : osStr;

        // Emphasize Update All button when updates are ready
        updateAllBtn.style_class = avail.length > 0
            ? 'ac-button ac-button-accent'
            : 'ac-button';

        // Notice banner (errors or reboot)
        if (errorMsg) {
            noticeCard.visible = true;
            noticeCard.style_class = 'ac-notice ac-level-bad';
            noticeIcon.icon_name = 'dialog-error-symbolic';
            noticeTitle.text = 'Check Error';
            noticeText.text = clip(errorMsg, 140);
        } else if (snap?.reboot_required) {
            noticeCard.visible = true;
            noticeCard.style_class = 'ac-notice ac-level-warn';
            noticeIcon.icon_name = 'system-reboot-symbolic';
            noticeTitle.text = 'Reboot Recommended';
            noticeText.text = clip((snap.reboot_reasons || []).join(' · ') || 'A new kernel or system library is waiting.', 140);
        } else {
            noticeCard.visible = false;
        }

        // Update all 4 category rows IN-PLACE
        for (const entry of catRows.values()) {
            const matched = nonClean.filter(entry.cat.match);
            const info = summarizeCategory(entry.cat, matched, pending.length);
            entry.row.style_class = `ac-row ac-cat-row ac-level-${info.level}`;
            entry.detailLbl.text = info.detail;
            setChip(entry.chip, info.chipText, info.level);
            for (let i = 0; i < entry.itemLines.length; i++) {
                const ln = entry.itemLines[i];
                if (i < info.lines.length) {
                    ln.text = info.lines[i];
                    ln.visible = true;
                } else {
                    ln.visible = false;
                }
            }
        }
    }

    function getBadgeLevel(snap) {
        if (!snap)
            return 'idle';
        const results = (snap.results || snap.tasks || []).filter(t => !isCleanupLayer(t.layer));
        let lv = 'ok';
        for (const r of results)
            lv = maxLevel(lv, statusLevel(r.status));
        if (snap.reboot_required)
            lv = maxLevel(lv, 'warn');
        return lv;
    }

    return {
        actor: page,
        updateSnapshot,
        getBadgeLevel,
        destroy() {},
    };
}
