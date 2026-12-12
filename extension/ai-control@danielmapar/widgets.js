// AI Fedora Control Center — shared Cairo gauges, layout primitives & formatters (GNOME Shell 50/51).

import Cairo from 'cairo';
import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import Gio from 'gi://Gio';
import Pango from 'gi://Pango';
import St from 'gi://St';

export const UID = GLib.uuid_string_random().replaceAll('-', '').slice(0, 12);
export const ALIGN = Clutter.ActorAlign;
export const EASE_OUT = Clutter.AnimationMode.EASE_OUT_CUBIC;

export const clamp = (v, lo, hi) => Math.min(hi, Math.max(lo, v));
export const num = v => (v === null || v === undefined || v === '' ? NaN : Number(v));

export function vbox(styleClass, extra = {}) {
    return new St.BoxLayout({
        orientation: Clutter.Orientation.VERTICAL,
        style_class: styleClass,
        ...extra,
    });
}

export function hbox(styleClass, extra = {}) {
    return new St.BoxLayout({
        orientation: Clutter.Orientation.HORIZONTAL,
        style_class: styleClass,
        ...extra,
    });
}

export function lbl(text, styleClass, extra = {}) {
    const label = new St.Label({text: `${text ?? ''}`, style_class: styleClass, ...extra});
    label.clutter_text.ellipsize = extra.ellipsize ?? Pango.EllipsizeMode.END;
    return label;
}

export function wrapped(text, styleClass, extra = {}) {
    const label = new St.Label({text: `${text ?? ''}`, style_class: styleClass, ...extra});
    label.clutter_text.line_wrap = true;
    label.clutter_text.line_wrap_mode = Pango.WrapMode.WORD_CHAR;
    label.clutter_text.ellipsize = Pango.EllipsizeMode.NONE;
    return label;
}

export function add(parent, ...children) {
    for (const c of children) {
        if (c)
            parent.add_child(c);
    }
    return parent;
}

export function clearBox(box) {
    if (!box)
        return;
    for (const child of box.get_children())
        child.destroy();
}

export function clip(v, n = 180) {
    const t = `${v ?? ''}`;
    return t.length > n ? `${t.slice(0, n - 1)}…` : t;
}

export function fmtBytes(bytes) {
    const n = num(bytes);
    if (!Number.isFinite(n) || n <= 0)
        return '0 B';
    const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
    let v = n;
    let idx = 0;
    while (v >= 1024 && idx < units.length - 1) {
        v /= 1024;
        idx++;
    }
    const digits = v >= 100 || idx === 0 ? 0 : v >= 10 ? 1 : 2;
    return `${v.toFixed(digits)} ${units[idx]}`;
}

export function fmtGiB(mib) {
    const n = num(mib);
    if (!Number.isFinite(n) || n < 0)
        return '—';
    if (n >= 1024)
        return `${(n / 1024).toFixed(1)} GiB`;
    return `${Math.round(n)} MiB`;
}

export function fmtAge(isoOrEpoch) {
    if (!isoOrEpoch)
        return 'never';
    let epochS = NaN;
    if (typeof isoOrEpoch === 'number') {
        epochS = isoOrEpoch > 1e12 ? isoOrEpoch / 1000 : isoOrEpoch;
    } else if (typeof isoOrEpoch === 'string') {
        const ms = Date.parse(isoOrEpoch);
        if (Number.isFinite(ms))
            epochS = ms / 1000;
    }
    if (!Number.isFinite(epochS))
        return 'recently';
    const diff = Math.max(0, Math.round(Date.now() / 1000 - epochS));
    if (diff < 10)
        return 'just now';
    if (diff < 60)
        return `${diff}s ago`;
    const m = Math.floor(diff / 60);
    if (m < 60)
        return `${m}m ago`;
    const h = Math.floor(m / 60);
    if (h < 48)
        return `${h}h ago`;
    return `${Math.floor(h / 24)}d ago`;
}

export const LEVEL_RANK = {idle: 0, ok: 1, cyan: 2, warn: 3, bad: 4};

export function maxLevel(...levels) {
    let best = 'idle';
    let rank = 0;
    for (const lv of levels) {
        const r = LEVEL_RANK[lv] ?? 0;
        if (r > rank) {
            best = lv;
            rank = r;
        }
    }
    return best;
}

export function statusLevel(status) {
    switch (status) {
    case 'UP_TO_DATE':
    case 'UPDATED':
    case 'CLEANED':
        return 'ok';
    case 'AVAILABLE':
    case 'DEFERRED':
    case 'PARTIAL':
        return 'warn';
    case 'FAILED':
        return 'bad';
    default:
        return 'idle';
    }
}

export function statusShort(status) {
    switch (status) {
    case 'UP_TO_DATE': return 'Current';
    case 'UPDATED': return 'Updated';
    case 'CLEANED': return 'Cleaned';
    case 'AVAILABLE': return 'Update';
    case 'DEFERRED': return 'Reboot';
    case 'PARTIAL': return 'Partial';
    case 'FAILED': return 'Failed';
    case 'SKIPPED': return 'Skipped';
    default: return 'Pending';
    }
}

export function makeChip(text, level = 'idle') {
    const chip = hbox(`ac-chip ac-level-${level}`, {y_align: ALIGN.CENTER});
    const dot = new St.Widget({style_class: 'ac-chip-dot', y_align: ALIGN.CENTER});
    const lab = lbl(text, 'ac-chip-label', {y_align: ALIGN.CENTER});
    return add(chip, dot, lab);
}

export function loadIcon(ext, spec, styleClass) {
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

function rgba(c, fallback) {
    if (!c)
        return fallback;
    return [c.red / 255, c.green / 255, c.blue / 255, c.alpha / 255];
}

function themeColor(node, prop, fallback) {
    try {
        const [ok, c] = node.lookup_color(prop, false);
        if (ok)
            return rgba(c, fallback);
    } catch {
        // Fallback when property is absent.
    }
    return fallback;
}

function themeDouble(node, prop, fallback) {
    try {
        const [ok, val] = node.lookup_double(prop, false);
        if (ok && Number.isFinite(val))
            return val;
    } catch {
        // Fallback.
    }
    return fallback;
}

// ---------------------------------------------------------------------------------------------
// AcRing — AI Tracker-style circular Cairo progress gauge
// ---------------------------------------------------------------------------------------------
export const AcRing = GObject.registerClass({
    GTypeName: `AcRing_${UID}`,
}, class AcRing extends St.DrawingArea {
    _init(styleClass = 'ac-ring ac-ring-lg', pct = 0) {
        super._init({style_class: styleClass});
        this._pct = clamp(num(pct) || 0, 0, 100);
        this.connect('repaint', () => this._repaint());
    }

    setValue(pct) {
        const next = clamp(num(pct) || 0, 0, 100);
        if (Math.abs(next - this._pct) > 0.05) {
            this._pct = next;
            this.queue_repaint();
        }
    }

    _repaint() {
        const cr = this.get_context();
        try {
            const [w, h] = this.get_surface_size();
            const size = Math.min(w, h);
            if (size <= 2)
                return;
            const node = this.get_theme_node();
            const track = themeColor(node, '-ac-ring-track', [1, 1, 1, 0.09]);
            const cFrom = themeColor(node, '-ac-ring-from', [0.48, 0.72, 1.0, 1]);
            const cTo = themeColor(node, '-ac-ring-to', [0.70, 0.48, 1.0, 1]);
            const thick = clamp(themeDouble(node, '-ac-ring-thickness', 0.11), 0.05, 0.25);

            const lw = Math.max(3, size * thick);
            const r = (size - lw) / 2 - 1;
            const cx = w / 2;
            const cy = h / 2;

            cr.setLineCap(Cairo.LineCap.ROUND);
            cr.setLineWidth(lw);

            // Background track
            cr.setSourceRGBA(...track);
            cr.arc(cx, cy, r, 0, Math.PI * 2);
            cr.stroke();

            // Active sweep
            const frac = clamp(this._pct / 100, 0, 1);
            if (frac > 0.004) {
                const start = -Math.PI / 2;
                const end = start + Math.PI * 2 * frac;
                const pat = new Cairo.LinearGradient(cx - r, cy - r, cx + r, cy + r);
                pat.addColorStopRGBA(0, ...cFrom);
                pat.addColorStopRGBA(1, ...cTo);
                cr.setSource(pat);
                cr.arc(cx, cy, r, start, end);
                cr.stroke();
            }
        } finally {
            cr.$dispose();
        }
    }
});

// ---------------------------------------------------------------------------------------------
// AcBar — AI Tracker-style linear horizontal Cairo bar gauge
// ---------------------------------------------------------------------------------------------
export const AcBar = GObject.registerClass({
    GTypeName: `AcBar_${UID}`,
}, class AcBar extends St.DrawingArea {
    _init(styleClass = 'ac-bar', pct = 0) {
        super._init({style_class: styleClass, x_expand: true});
        this._pct = clamp(num(pct) || 0, 0, 100);
        this.connect('repaint', () => this._repaint());
    }

    setValue(pct) {
        const next = clamp(num(pct) || 0, 0, 100);
        if (Math.abs(next - this._pct) > 0.1) {
            this._pct = next;
            this.queue_repaint();
        }
    }

    _repaint() {
        const cr = this.get_context();
        try {
            const [w, h] = this.get_surface_size();
            if (w <= 2 || h <= 1)
                return;
            const node = this.get_theme_node();
            const track = themeColor(node, '-ac-ring-track', [1, 1, 1, 0.09]);
            const cFrom = themeColor(node, '-ac-ring-from', [0.48, 0.72, 1.0, 1]);
            const cTo = themeColor(node, '-ac-ring-to', [0.70, 0.48, 1.0, 1]);

            const r = h / 2;
            const roundedRect = (x, y, rw, rh, rad) => {
                const rr = Math.min(rad, rw / 2, rh / 2);
                cr.newSubPath();
                cr.arc(x + rw - rr, y + rr, rr, -Math.PI / 2, 0);
                cr.arc(x + rw - rr, y + rh - rr, rr, 0, Math.PI / 2);
                cr.arc(x + rr, y + rh - rr, rr, Math.PI / 2, Math.PI);
                cr.arc(x + rr, y + rr, rr, Math.PI, Math.PI * 1.5);
                cr.closePath();
            };

            roundedRect(0, 0, w, h, r);
            cr.setSourceRGBA(...track);
            cr.fill();

            const frac = clamp(this._pct / 100, 0, 1);
            if (frac > 0.005) {
                const fw = Math.max(h, w * frac);
                const pat = new Cairo.LinearGradient(0, 0, w, 0);
                pat.addColorStopRGBA(0, ...cFrom);
                pat.addColorStopRGBA(1, ...cTo);
                roundedRect(0, 0, fw, h, r);
                cr.setSource(pat);
                cr.fill();
            }
        } finally {
            cr.$dispose();
        }
    }
});

// ---------------------------------------------------------------------------------------------
// AcProgress — thin animated shimmer strip under the 3 segmented tabs while checking/streaming
// ---------------------------------------------------------------------------------------------
export const AcProgress = GObject.registerClass({
    GTypeName: `AcProgress_${UID}`,
}, class AcProgress extends St.DrawingArea {
    _init(styleClass = 'ac-progress') {
        super._init({style_class: styleClass, x_expand: true});
        this._active = false;
        this._phase = 0;
        this._timerId = 0;
        this.connect('repaint', () => this._repaint());
        this.connect('destroy', () => this._stopTimer());
    }

    setActive(active) {
        const on = Boolean(active);
        if (on === this._active)
            return;
        this._active = on;
        if (on) {
            this._startTimer();
        } else {
            this._stopTimer();
            this.queue_repaint();
        }
    }

    _startTimer() {
        if (this._timerId)
            return;
        this._timerId = GLib.timeout_add(GLib.PRIORITY_DEFAULT_IDLE, 42, () => {
            if (!this._active) {
                this._timerId = 0;
                return GLib.SOURCE_REMOVE;
            }
            this._phase = (this._phase + 0.045) % 1.0;
            this.queue_repaint();
            return GLib.SOURCE_CONTINUE;
        });
    }

    _stopTimer() {
        if (this._timerId) {
            GLib.source_remove(this._timerId);
            this._timerId = 0;
        }
    }

    _repaint() {
        const cr = this.get_context();
        try {
            const [w, h] = this.get_surface_size();
            if (!this._active || w <= 4 || h <= 0)
                return;
            const node = this.get_theme_node();
            const col = themeColor(node, '-ac-progress-color', [0.31, 0.88, 0.80, 1]);
            const span = w * 0.36;
            const x = -span + (w + span * 2) * this._phase;
            const pat = new Cairo.LinearGradient(x, 0, x + span, 0);
            pat.addColorStopRGBA(0, col[0], col[1], col[2], 0);
            pat.addColorStopRGBA(0.5, col[0], col[1], col[2], 0.92);
            pat.addColorStopRGBA(1, col[0], col[1], col[2], 0);
            cr.setSource(pat);
            cr.rectangle(0, 0, w, h);
            cr.fill();
        } finally {
            cr.$dispose();
        }
    }
});

export function makeRingStack(sizeClass, pct, unitText = 'used', level = 'ok') {
    const stack = new St.Widget({
        layout_manager: new Clutter.BinLayout(),
        style_class: `ac-ring-stack ${sizeClass}-stack ac-level-${level}`,
        x_align: ALIGN.CENTER,
        y_align: ALIGN.CENTER,
    });
    const ring = new AcRing(`ac-ring ${sizeClass} ac-level-${level}`, pct);
    const center = vbox('ac-ring-center', {
        x_align: ALIGN.CENTER,
        y_align: ALIGN.CENTER,
        x_expand: true,
        y_expand: true,
    });
    const pctText = `${Math.round(clamp(num(pct) || 0, 0, 100))}%`;
    const pctLabel = lbl(pctText, pctText.length >= 4 ? 'ac-ring-pct ac-ring-pct-wide' : 'ac-ring-pct', {
        x_align: ALIGN.CENTER,
    });
    const unitLabel = lbl(unitText, 'ac-ring-unit', {x_align: ALIGN.CENTER});
    add(center, pctLabel, unitLabel);
    stack.add_child(ring);
    stack.add_child(center);
    return {stack, ring, pctLabel, unitLabel};
}

// ---------------------------------------------------------------------------------------------
// makeDrawer — calm progressive-disclosure drawer (collapsed by default)
// ---------------------------------------------------------------------------------------------
export function makeDrawer(title, opts = {}) {
    let open = Boolean(opts.open);
    const box = vbox(`ac-drawer ${opts.styleClass ?? ''}`.trim(), {x_expand: true});

    const headerBtn = new St.Button({
        style_class: 'ac-drawer-head',
        can_focus: true,
        x_expand: true,
        toggle_mode: true,
        checked: open,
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
        headerBtn.checked = open;
        chevron.text = open ? '▾' : '▸';
        body.visible = open;
        opts.onToggle?.(open);
    };

    headerBtn.connect('clicked', () => setOpen(!open));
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
            summaryLabel.text = s;
            summaryLabel.visible = s.length > 0;
        },
    };
}
