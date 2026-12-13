// AI Fedora Control Center — Cairo progress gauges (AcRing, AcBar, AcProgress, makeRingStack).
// Zero static sibling imports: receives widgets via createGauges(widgets) keyed by widgets.UID.

import Cairo from 'cairo';
import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import St from 'gi://St';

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

const _gaugeCache = new Map();

export function createGauges(widgets) {
    const {UID, ALIGN, add, clamp, lbl, num, vbox} = widgets;
    if (_gaugeCache.has(UID))
        return _gaugeCache.get(UID);

    const AcRing = GObject.registerClass({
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
                cr.setSourceRGBA(...track);
                cr.arc(cx, cy, r, 0, Math.PI * 2);
                cr.stroke();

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

    const AcBar = GObject.registerClass({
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

    const AcProgress = GObject.registerClass({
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

    function makeRingStack(sizeClass, pct, unitText = 'used', level = 'ok') {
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

    const bundle = {AcRing, AcBar, AcProgress, makeRingStack};
    _gaugeCache.set(UID, bundle);
    return bundle;
}
