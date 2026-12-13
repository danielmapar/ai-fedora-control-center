// AI Fedora Control Center — Top-bar button, 3-tab menu chrome, badge & footer view helpers.
// Zero static sibling imports: receives widgets & gauges via factory opts.

import Clutter from 'gi://Clutter';
import St from 'gi://St';

export const TABS = [
    {key: 'updates', name: 'Updates', iconFile: 'updates-tab-symbolic.svg', fallbackIcons: ['software-update-available-symbolic']},
    {key: 'hardware', name: 'Hardware', iconFile: 'hardware-tab-symbolic.svg', fallbackIcons: ['sensors-fan-symbolic', 'preferences-system-symbolic']},
    {key: 'optimize', name: 'Optimize', iconFile: 'optimize-tab-symbolic.svg', fallbackIcons: ['speedometer-symbolic', 'drive-harddisk-symbolic']},
];

const PANEL_ICON = {
    iconFile: 'ai-control-symbolic.svg',
    fallbackIcons: ['preferences-system-symbolic', 'org.gnome.SystemMonitor-symbolic'],
};

export function buildPanelChrome(ext, widgets) {
    const {ALIGN, hbox, loadIcon} = widgets;
    const panelBox = hbox('ac-panel-box', {y_align: ALIGN.CENTER});
    const panelIcon = loadIcon(ext, PANEL_ICON, 'ac-panel-icon');
    const panelBadge = new St.Widget({
        style_class: 'ac-panel-badge',
        y_align: ALIGN.START,
        visible: false,
    });
    const iconStack = new St.Widget({
        layout_manager: new Clutter.BinLayout(),
        y_align: ALIGN.CENTER,
    });
    iconStack.add_child(panelIcon);
    iconStack.add_child(new St.Bin({
        child: panelBadge,
        x_expand: true,
        y_expand: true,
        x_align: ALIGN.END,
        y_align: ALIGN.START,
    }));
    panelBox.add_child(iconStack);
    return {panelBox, panelIcon, panelBadge};
}

export function buildMenuChrome(ext, widgets, gauges, {activeTab, onSelectTab, onRefresh}) {
    const {ALIGN, add, hbox, lbl, loadIcon, vbox} = widgets;
    const {AcProgress} = gauges;

    const root = vbox(`ac-root ac-${activeTab}`, {x_expand: true});

    const tabsBar = hbox('ac-tabs', {x_expand: true});
    const tabButtons = {};
    const tabDots = {};
    for (const t of TABS) {
        const btn = new St.Button({
            style_class: `ac-tab ac-tab-${t.key}`,
            toggle_mode: true,
            checked: t.key === activeTab,
            can_focus: true,
            x_expand: true,
        });
        const inner = hbox('ac-tab-inner', {x_align: ALIGN.CENTER, y_align: ALIGN.CENTER});
        const dot = new St.Widget({style_class: 'ac-tab-dot', y_align: ALIGN.CENTER, visible: false});
        add(inner, loadIcon(ext, t, 'ac-tab-icon'), lbl(t.name, 'ac-tab-label', {y_align: ALIGN.CENTER}), dot);
        btn.set_child(inner);
        btn.connect('clicked', () => onSelectTab(t.key));
        tabButtons[t.key] = btn;
        tabDots[t.key] = dot;
        tabsBar.add_child(btn);
    }
    root.add_child(tabsBar);

    const progress = new AcProgress(`ac-progress ac-${activeTab}`);
    root.add_child(progress);

    const scroll = new St.ScrollView({
        style_class: 'ac-viewport-scroll',
        hscrollbar_policy: St.PolicyType.NEVER,
        vscrollbar_policy: St.PolicyType.AUTOMATIC,
        overlay_scrollbars: true,
        x_expand: true,
    });
    const content = vbox('ac-content', {x_expand: true});
    scroll.set_child(content);
    root.add_child(scroll);

    const footer = hbox('ac-footer', {x_expand: true, y_align: ALIGN.CENTER});
    const footerStatus = lbl('Ready', 'ac-footer-status', {x_expand: true, y_align: ALIGN.CENTER});
    const refreshBtn = new St.Button({
        style_class: 'ac-refresh',
        can_focus: true,
        y_align: ALIGN.CENTER,
        accessible_name: 'Refresh updates and hardware telemetry',
    });
    const refInner = hbox('ac-refresh-inner', {y_align: ALIGN.CENTER});
    add(refInner,
        new St.Icon({icon_name: 'view-refresh-symbolic', style_class: 'ac-refresh-icon', y_align: ALIGN.CENTER}),
        lbl('Refresh', 'ac-refresh-label', {y_align: ALIGN.CENTER}));
    refreshBtn.set_child(refInner);
    refreshBtn.connect('clicked', () => onRefresh());
    add(footer, footerStatus, refreshBtn);
    root.add_child(footer);

    return {root, tabsBar, tabButtons, tabDots, progress, scroll, content, footerStatus, refreshBtn};
}

export function paintBadges(chrome, widgets, levels) {
    const {maxLevel, setClass, setVisible} = widgets;
    for (const [key, lv] of Object.entries(levels)) {
        const dot = chrome.tabDots[key];
        if (!dot)
            continue;
        setVisible(dot, lv === 'warn' || lv === 'bad' || lv === 'cyan');
        setClass(dot, `ac-tab-dot ac-level-${lv}`);
    }
    const overall = maxLevel(levels.updates, levels.hardware, levels.optimize);
    setVisible(chrome.panelBadge, overall === 'warn' || overall === 'bad' || overall === 'cyan');
    setClass(chrome.panelBadge, `ac-panel-badge ac-level-${overall}`);
}

export function updateFooterView(footerStatus, widgets, state) {
    const {clip, fmtAge, setClass, setText} = widgets;
    if (state.updLoading) {
        const done = (state.updSnap?.results?.length ?? state.updSnap?.tasks?.length) || 0;
        const left = state.updSnap?.pending?.length || 0;
        const tot = done + left;
        setText(footerStatus, tot > 0 ? `Checking ${done} of ${tot}…` : 'Checking for updates…');
        setClass(footerStatus, 'ac-footer-status ac-footer-busy');
        return;
    }
    if (state.activeTab === 'hardware') {
        if (state.hwError) {
            setText(footerStatus, clip(state.hwError, 46));
            setClass(footerStatus, 'ac-footer-status ac-footer-warn');
        } else if (state.hwStreamActive) {
            const mode = state.hwSnap?.daemon_connected
                ? (state.hwViaSocket ? 'Live · Direct socket' : 'Live · Daemon')
                : 'Live · Read-only';
            setText(footerStatus, mode);
            setClass(footerStatus, 'ac-footer-status ac-footer-ok');
        } else {
            setText(footerStatus, state.hwSnap ? 'Cached snapshot' : 'Hardware idle');
            setClass(footerStatus, 'ac-footer-status');
        }
        return;
    }
    if (state.updError) {
        setText(footerStatus, clip(state.updError, 46));
        setClass(footerStatus, 'ac-footer-status ac-footer-warn');
        return;
    }
    const age = state.lastCompletedUpdSnap?.timestamp_utc
        ? fmtAge(state.lastCompletedUpdSnap.timestamp_utc)
        : 'not checked yet';
    setText(footerStatus, `Checked ${age}`);
    setClass(footerStatus, 'ac-footer-status');
}

export function createFallbackHardwareTab(widgets) {
    const {add, vbox, wrapped} = widgets;
    return {
        actor: add(vbox('ac-tab-page ac-hardware', {x_expand: true}), wrapped('Hardware module unavailable.', 'ac-muted')),
        applySnapshot() {},
        badgeLevel() { return 'idle'; },
        selectSubTab() {},
        destroy() {},
    };
}
