// AI Fedora Control Center — St/Clutter widget builders composed with pure dom-helpers.
// Zero static sibling imports: receives domHelpers from ui.js to avoid double-loading on hot-reload.

import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import Gio from 'gi://Gio';
import Pango from 'gi://Pango';
import St from 'gi://St';

export const UID = GLib.uuid_string_random().replaceAll('-', '').slice(0, 12);
export const ALIGN = Clutter.ActorAlign;
export const EASE_OUT = Clutter.AnimationMode.EASE_OUT_CUBIC;

export function createWidgets(domHelpers) {
    const {setChecked, setText, setVisible} = domHelpers;

    function vbox(styleClass, extra = {}) {
        return new St.BoxLayout({
            orientation: Clutter.Orientation.VERTICAL,
            style_class: styleClass,
            ...extra,
        });
    }

    function hbox(styleClass, extra = {}) {
        return new St.BoxLayout({
            orientation: Clutter.Orientation.HORIZONTAL,
            style_class: styleClass,
            ...extra,
        });
    }

    function lbl(text, styleClass, extra = {}) {
        const label = new St.Label({text: `${text ?? ''}`, style_class: styleClass, ...extra});
        label.clutter_text.ellipsize = extra.ellipsize ?? Pango.EllipsizeMode.END;
        return label;
    }

    function wrapped(text, styleClass, extra = {}) {
        const label = new St.Label({text: `${text ?? ''}`, style_class: styleClass, ...extra});
        label.clutter_text.line_wrap = true;
        label.clutter_text.line_wrap_mode = Pango.WrapMode.WORD_CHAR;
        label.clutter_text.ellipsize = Pango.EllipsizeMode.NONE;
        return label;
    }

    function add(parent, ...children) {
        for (const c of children) {
            if (c)
                parent.add_child(c);
        }
        return parent;
    }

    function clearBox(box) {
        if (!box)
            return;
        for (const child of box.get_children())
            child.destroy();
    }

    function makeChip(text, level = 'idle') {
        const chip = hbox(`ac-chip ac-level-${level}`, {y_align: ALIGN.CENTER, x_align: ALIGN.CENTER});
        const dot = new St.Widget({style_class: 'ac-chip-dot', y_align: ALIGN.CENTER});
        const lab = lbl(text, 'ac-chip-label', {y_align: ALIGN.CENTER});
        return add(chip, dot, lab);
    }

    function loadIcon(ext, spec, styleClass) {
        const icon = new St.Icon({style_class: styleClass, y_align: ALIGN.CENTER});
        if (spec?.iconFile && ext?.path) {
            const p = GLib.build_filenamev([ext.path, 'icons', spec.iconFile]);
            if (GLib.file_test(p, GLib.FileTest.EXISTS)) {
                icon.gicon = Gio.icon_new_for_string(p);
                return icon;
            }
        }
        const fallbacks = spec?.fallbackIcons ?? (typeof spec === 'string' ? [spec] : []);
        if (fallbacks.length > 0)
            icon.icon_name = fallbacks[0];
        return icon;
    }

    function makeDrawer(title, opts = {}) {
        let open = Boolean(opts.open);
        const box = vbox(`ac-drawer ${opts.styleClass ?? ''}`.trim(), {x_expand: true});

        const headerBtn = new St.Button({
            style_class: 'ac-drawer-head',
            can_focus: true,
            x_expand: true,
            toggle_mode: true,
            checked: open,
            accessible_name: opts.accessibleName ?? title,
        });
        const headRow = hbox('ac-drawer-head-row', {x_expand: true, y_align: ALIGN.CENTER});
        const chevron = lbl(open ? '▾' : '▸', 'ac-drawer-chev', {y_align: ALIGN.CENTER});
        const titleLabel = lbl(title, 'ac-drawer-title', {x_expand: true, y_align: ALIGN.CENTER});
        const summaryLabel = lbl(opts.summary ?? '', 'ac-drawer-summary', {y_align: ALIGN.CENTER});
        summaryLabel.visible = Boolean(opts.summary);
        add(headRow, chevron, titleLabel, summaryLabel);
        headerBtn.set_child(headRow);

        const body = vbox(`ac-drawer-body ${opts.bodyClass ?? ''}`.trim(), {
            x_expand: true,
            visible: open,
        });

        const setOpen = next => {
            const val = Boolean(next);
            if (val === open)
                return;
            open = val;
            setChecked(headerBtn, open);
            setText(chevron, open ? '▾' : '▸');
            setVisible(body, open);
            opts.onToggle?.(open);
        };

        headerBtn.connect('clicked', () => setOpen(!open));
        if (opts.onFocus)
            headerBtn.connect('key-focus-in', () => opts.onFocus(headerBtn));
        add(box, headerBtn, body);

        return {
            box,
            headerBtn,
            body,
            titleLabel,
            summaryLabel,
            chevron,
            isOpen: () => open,
            setOpen,
            setSummary(text) {
                const s = `${text ?? ''}`;
                setText(summaryLabel, s);
                setVisible(summaryLabel, s.length > 0);
            },
        };
    }

    return {
        ...domHelpers,
        UID,
        ALIGN,
        EASE_OUT,
        vbox,
        hbox,
        lbl,
        wrapped,
        add,
        clearBox,
        makeChip,
        loadIcon,
        makeDrawer,
    };
}
