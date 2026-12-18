// AI Fedora Control Center — Tab 1: Updates (calm, zero-flicker in-place 4-category view).
// Zero static sibling imports: receives widgets & presentation via factory opts.

import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import St from 'gi://St';

export function createUpdatesTab({
    widgets,
    presentation,
    launchUpdaterTerminal,
    scheduleFit,
    scrollIntoView,
}) {
    const {
        ALIGN, add, hbox, lbl, makeChip, makeDrawer, setChip, setClass,
        setText, setVisible, vbox, wrapped,
    } = widgets;
    const {
        UPDATE_CATEGORIES, computeUpdatesBadgeLevel, reduceUpdatesPresentation,
    } = presentation;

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
        accessible_name: 'Update all packages and tools',
    });
    updateAllBtn.connect('key-focus-in', () => scrollIntoView?.(heroCard));
    updateAllBtn.connect('clicked', () =>
        launchUpdaterTerminal(['--cleanup', 'none', '--snapshot-file', 'none'], 'AI Control — Update All'));

    add(heroTop, statusDot, heroText, updateAllBtn);
    const heroReasonLbl = wrapped('', 'ac-upd-reason', {x_expand: true, visible: false});
    add(heroCard, heroTop, heroReasonLbl);
    page.add_child(heroCard);

    // 2. Conditional Notice Banner (errors / stale-cache / secondary reboot — hidden when clean or single-banner reboot)
    const noticeCard = hbox('ac-notice ac-level-warn', {x_expand: true, visible: false});
    const noticeIcon = new St.Icon({
        icon_name: 'dialog-warning-symbolic',
        style_class: 'ac-notice-icon',
        y_align: ALIGN.START,
    });
    const noticeBody = vbox('ac-notice-body', {x_expand: true});
    const noticeTitle = wrapped('', 'ac-notice-title', {x_expand: true});
    const noticeText = wrapped('', 'ac-notice-text', {x_expand: true});
    add(noticeBody, noticeTitle, noticeText);
    add(noticeCard, noticeIcon, noticeBody);
    page.add_child(noticeCard);

    // 3. 4 Click-to-Expand Category Rows (in-place updates, zero clearBox churn!)
    const listCard = vbox('ac-card ac-list-card', {x_expand: true});
    const catRows = new Map();

    for (const cat of UPDATE_CATEGORIES) {
        let expanded = false;
        const wrap = vbox('ac-cat-wrap', {x_expand: true});

        const rowBtn = new St.Button({
            style_class: 'ac-cat-row-btn',
            can_focus: true,
            x_expand: true,
            accessible_name: `Expand ${cat.title}`,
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
            const line = wrapped('', 'ac-row-item', {x_expand: true, visible: false});
            itemLines.push(line);
            itemsBox.add_child(line);
        }
        const moreLine = lbl('', 'ac-row-more', {x_expand: true, visible: false});
        itemsBox.add_child(moreLine);

        rowBtn.connect('key-focus-in', () => scrollIntoView?.(wrap));
        rowBtn.connect('clicked', () => {
            expanded = !expanded;
            setText(chev, expanded ? '▾' : '▸');
            setVisible(itemsBox, expanded);
            scheduleFit?.();
            if (expanded)
                scrollIntoView?.(wrap);
        });

        add(wrap, rowBtn, itemsBox);
        listCard.add_child(wrap);
        catRows.set(cat.id, {
            cat, wrap, row, detailLbl, chip, chev, itemsBox, itemLines, moreLine,
            isExpanded: () => expanded,
        });
    }
    page.add_child(listCard);

    // 4. Collapsed "More Actions" Drawer (subset actions pass --snapshot-file none)
    const moreDrawer = makeDrawer('More Actions', {
        summary: 'Schedule · Sync · User tools',
        onFocus: btn => scrollIntoView?.(btn),
        onToggle: open => {
            scheduleFit?.();
            if (open) {
                scrollIntoView?.(moreDrawer.box);
                configure(['status']);
            }
        },
    });
    const moreRow = hbox('ac-actions-row', {x_expand: true});
    const syncBtn = new St.Button({
        label: 'Sync Repos & Skills',
        style_class: 'ac-button',
        can_focus: true,
        x_expand: true,
    });
    syncBtn.connect('key-focus-in', () => scrollIntoView?.(moreDrawer.box));
    syncBtn.connect('clicked', () =>
        launchUpdaterTerminal(
            ['--only', 'git-repos,ai-skills', '--cleanup', 'none', '--snapshot-file', 'none'],
            'AI Control — Sync Repos & Skills'
        ));

    const userBtn = new St.Button({
        label: 'Update User Tools',
        style_class: 'ac-button',
        can_focus: true,
        x_expand: true,
    });
    userBtn.connect('key-focus-in', () => scrollIntoView?.(moreDrawer.box));
    userBtn.connect('clicked', () =>
        launchUpdaterTerminal(
            ['--no-sudo', '--cleanup', 'none', '--snapshot-file', 'none'],
            'AI Control — Update User Tools'
        ));

    add(moreRow, syncBtn, userBtn);
    const scheduleRow = hbox('ac-actions-row', {x_expand: true, y_align: ALIGN.CENTER});
    const status = wrapped('Checking schedule…', 'ac-upd-sub', {x_expand: true});
    const time = lbl('09:00', 'ac-schedule-time', {y_align: ALIGN.CENTER});
    const step = (label, delta) => {
        const button = new St.Button({
            label, style_class: 'ac-button', can_focus: true,
            accessible_name: delta < 0 ? '15 minutes earlier' : '15 minutes later',
        });
        button.connect('clicked', () => {
            const [hours, minutes] = time.text.split(':').map(Number);
            const next = (hours * 60 + minutes + delta + 1440) % 1440;
            const two = n => String(n).padStart(2, '0');
            setText(time, `${two(Math.floor(next / 60))}:${two(next % 60)}`);
        });
        return button;
    };
    const earlier = step('−', -15);
    const later = step('+', 15);
    const save = new St.Button({label: 'Enable', style_class: 'ac-button ac-button-accent', can_focus: true});
    const pause = new St.Button({label: 'Pause', style_class: 'ac-button', can_focus: true, visible: false});
    const controls = [earlier, later, save, pause];
    for (const control of controls)
        control.connect('key-focus-in', () => scrollIntoView?.(moreDrawer.box));
    add(scheduleRow, lbl('Daily updates', 'ac-upd-title', {x_expand: true}), earlier, time, later, save, pause);
    const hint = wrapped('Updates user tools, repositories and skills. System packages still need approval.',
        'ac-upd-sub', {x_expand: true});
    add(moreDrawer.body, scheduleRow, status, hint);
    let busy = false;
    let destroyed = false;
    async function configure(args) {
        if (busy || destroyed)
            return;
        busy = true;
        for (const control of controls)
            control.reactive = control.can_focus = false;
        setText(status, args[0] === 'status' ? 'Checking schedule…' : 'Saving schedule…');
        try {
            const bin = GLib.build_filenamev([GLib.get_home_dir(), '.local', 'bin', 'ai-control-schedule']);
            const proc = Gio.Subprocess.new([bin, ...args],
                Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_SILENCE);
            const output = await new Promise((resolve, reject) => {
                proc.communicate_utf8_async(null, null, (p, result) => {
                    try {
                        const [, stdout] = p.communicate_utf8_finish(result);
                        resolve(stdout);
                    } catch (e) {
                        reject(e);
                    }
                });
            });
            if (destroyed)
                return;
            if (!proc.get_successful())
                throw new Error('Schedule command failed');
            const state = JSON.parse(output);
            const on = state.enabled && state.active;
            setText(time, state.time);
            save.label = on ? 'Save' : 'Enable';
            setVisible(pause, state.enabled || state.active);
            setText(status, on ? `Every day at ${state.time} local time` :
                state.enabled || state.active ? 'Schedule needs attention. Enable to repair.' : 'Automatic updates are off');
        } catch (_e) {
            if (!destroyed)
                setText(status, 'Could not verify the schedule. Run ai-control schedule status.');
        } finally {
            busy = false;
            if (!destroyed) {
                for (const control of controls)
                    control.reactive = control.can_focus = true;
                scheduleFit?.();
            }
        }
    }
    save.connect('clicked', () => configure(['daily', time.text]));
    pause.connect('clicked', () => configure(['off']));
    moreDrawer.body.add_child(moreRow);
    page.add_child(moreDrawer.box);

    function updateSnapshot(snap, loading, errorMsg, staleInfo = null) {
        const view = reduceUpdatesPresentation(snap, loading, errorMsg, staleInfo);

        setClass(heroCard, `ac-card ac-upd-hero ac-level-${view.heroLv}`);
        setText(heroTitle, view.title);
        setText(heroSub, view.subtitle);
        setText(heroReasonLbl, view.heroReason);
        setVisible(heroReasonLbl, Boolean(view.heroReason));

        setClass(updateAllBtn, view.emphasizeUpdateAll ? 'ac-button ac-button-accent' : 'ac-button');

        if (view.notice) {
            setVisible(noticeCard, true);
            setClass(noticeCard, `ac-notice ac-level-${view.notice.level}`);
            if (noticeIcon.icon_name !== view.notice.icon)
                noticeIcon.icon_name = view.notice.icon;
            setText(noticeTitle, view.notice.title);
            setText(noticeText, view.notice.text);
        } else {
            setVisible(noticeCard, false);
        }

        for (const [id, entry] of catRows.entries()) {
            const info = view.categories.get(id);
            if (!info)
                continue;
            setClass(entry.row, `ac-row ac-cat-row ac-level-${info.level}`);
            setText(entry.detailLbl, info.detail);
            setChip(entry.chip, info.chipText, info.level);
            for (let i = 0; i < entry.itemLines.length; i++) {
                const ln = entry.itemLines[i];
                if (i < info.lines.length) {
                    setText(ln, info.lines[i]);
                    setVisible(ln, true);
                } else {
                    setVisible(ln, false);
                }
            }
            if (info.moreCount > 0) {
                setText(entry.moreLine, `… and ${info.moreCount} more`);
                setVisible(entry.moreLine, true);
            } else {
                setVisible(entry.moreLine, false);
            }
        }
    }

    return {
        actor: page,
        updateSnapshot,
        getBadgeLevel: (snap, errorMsg = null) => computeUpdatesBadgeLevel(snap, errorMsg),
        destroy() { destroyed = true; },
    };
}
