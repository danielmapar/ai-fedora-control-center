// AI Fedora Control Center — Interactive Cairo DragBar (GNOME Shell 50/51).
// Features stage-captured drag release (never locks up off-bar), keyboard slider navigation,
// ARIA role/name/value announcements, and focus scroll-into-view.

import Atk from 'gi://Atk';
import Cairo from 'cairo';
import Clutter from 'gi://Clutter';
import GObject from 'gi://GObject';
import St from 'gi://St';

function roundedRect(cr, x, y, w, h, r) {
    if (w <= 0 || h <= 0)
        return;
    const rad = Math.min(r, w / 2, h / 2);
    cr.newSubPath();
    cr.arc(x + w - rad, y + rad, rad, -Math.PI / 2, 0);
    cr.arc(x + w - rad, y + h - rad, rad, 0, Math.PI / 2);
    cr.arc(x + rad, y + h - rad, rad, Math.PI / 2, Math.PI);
    cr.arc(x + rad, y + rad, rad, Math.PI, 3 * Math.PI / 2);
    cr.closePath();
}

const _dragBarClasses = new Map();

export function getHwDragBarClass(widgets, dragMod) {
    const {UID, ALIGN, clamp} = widgets;
    const {createDragController, fractionToValue, stepNumericValue, valueToFraction} = dragMod;

    let HwDragBar = _dragBarClasses.get(UID);
    if (HwDragBar)
        return HwDragBar;

    HwDragBar = GObject.registerClass({
        GTypeName: `AiControlHwDragBar_${UID}`,
    }, class HwDragBar extends St.DrawingArea {
        _init({
            interactive = true,
            palette = 'cyan',
            accessibleName = 'Slider',
            minValue = 0,
            maxValue = 100,
            stepValue = 5,
            quantizeStep = 1,
            unit = '%',
            stepFraction = 0.05,
            pageFraction = 0.10,
            onPreview = null,
            onCommit = null,
            onFocus = null,
        } = {}) {
            super._init({
                style_class: interactive ? 'ac-hw-bar' : 'ac-hw-bar-slim',
                x_expand: true,
                y_align: ALIGN.CENTER,
                reactive: interactive,
                can_focus: interactive,
                track_hover: interactive,
                accessible_role: interactive ? Atk.Role.SLIDER : Atk.Role.PROGRESS_BAR,
                accessible_name: accessibleName,
            });
            this._interactive = interactive;
            this._palette = palette;
            this._baseName = accessibleName;
            this._minValue = Number.isFinite(minValue) ? minValue : 0;
            this._maxValue = Number.isFinite(maxValue) && maxValue > this._minValue ? maxValue : this._minValue + 100;
            this._stepValue = Number.isFinite(stepValue) && stepValue > 0 ? stepValue : 5;
            this._quantizeStep = Number.isFinite(quantizeStep) && quantizeStep > 0 ? quantizeStep : 1;
            this._unit = `${unit ?? ''}`;
            this._stepFraction = stepFraction;
            this._pageFraction = pageFraction;
            this._fraction = 0;
            this._exactValue = null;
            this._pendingExact = null;
            this._marker = null;
            this._valueText = '';

            try {
                // Native GNOME Shell St.GenericAccessible (same C-backed Atk.Value bridge as
                // Shell's BarLevel/Slider) — avoids JS Atk.GObjectAccessible vfunc FFI hazards.
                this._accessible = St.GenericAccessible.new_for_actor(this);
                this.set_accessible(this._accessible);
                this._accessible.connect('get-current-value', () => this.getValue());
                this._accessible.connect('get-minimum-value', () => this._minValue);
                this._accessible.connect('get-maximum-value', () => this._maxValue);
                this._accessible.connect('get-minimum-increment', () => this._stepValue);
                this._accessible.connect('set-current-value', (_acc, value) => this.setValueFromAccessible(value));
            } catch {
                this._accessible = null;
            }
            this._syncAccessibleName();

            this._ctrl = createDragController({
                getGeometry: () => {
                    const [ax] = this.get_transformed_position();
                    const [w] = this.get_transformed_size();
                    return {x: ax, width: w};
                },
                onFractionChange: f => {
                    this._fraction = f;
                    this._exactValue = null;
                    this._syncAccessibleName();
                    this.queue_repaint();
                },
                onPreview: f => onPreview?.(f, this._pendingExact),
                onCommit: f => onCommit?.(f, this._pendingExact),
                attachStageCapture: handler => {
                    const stage = global?.stage;
                    if (!stage)
                        return null;
                    return stage.connect('captured-event', (_actor, ev) => {
                        const type = ev.type();
                        if (type === Clutter.EventType.MOTION) {
                            const [ex] = ev.get_coords();
                            if (handler('motion', ex, 1))
                                return Clutter.EVENT_STOP;
                        } else if (type === Clutter.EventType.BUTTON_RELEASE) {
                            const [ex] = ev.get_coords();
                            if (handler('button-release', ex, ev.get_button()))
                                return Clutter.EVENT_STOP;
                        }
                        return Clutter.EVENT_PROPAGATE;
                    });
                },
                detachStageCapture: id => {
                    try {
                        global?.stage?.disconnect(id);
                    } catch {
                        // Ignore already-disconnected stage handle.
                    }
                },
            });

            this.connect('repaint', () => this._draw());
            this.connect('destroy', () => {
                this._accessible = null;
                this._ctrl.destroy();
            });

            if (interactive) {
                this.connect('key-focus-in', () => onFocus?.(this));
                this.connect('button-press-event', (_a, ev) => {
                    if (this._ctrl.isDisabled || ev.get_button() !== 1)
                        return Clutter.EVENT_PROPAGATE;
                    this.grab_key_focus?.();
                    const [ex] = ev.get_coords();
                    this._ctrl.startDrag(ex);
                    return Clutter.EVENT_STOP;
                });
                this.connect('motion-event', (_a, ev) => {
                    if (!this._ctrl.isDragging)
                        return Clutter.EVENT_PROPAGATE;
                    const [ex] = ev.get_coords();
                    return this._ctrl.onMotion(ex) ? Clutter.EVENT_STOP : Clutter.EVENT_PROPAGATE;
                });
                this.connect('button-release-event', (_a, ev) => {
                    if (!this._ctrl.isDragging)
                        return Clutter.EVENT_PROPAGATE;
                    const [ex] = ev.get_coords();
                    return this._ctrl.onRelease(ex, ev.get_button())
                        ? Clutter.EVENT_STOP
                        : Clutter.EVENT_PROPAGATE;
                });
                this.connect('key-press-event', (_a, ev) => {
                    if (this._ctrl.isDisabled)
                        return Clutter.EVENT_PROPAGATE;
                    const sym = ev.get_key_symbol();
                    const pageStep = Math.max(
                        this._stepValue * 2,
                        Math.round((this._maxValue - this._minValue) * this._pageFraction)
                    );
                    if (sym === Clutter.KEY_Left || sym === Clutter.KEY_Down) {
                        this.stepValueBy(-this._stepValue);
                        return Clutter.EVENT_STOP;
                    }
                    if (sym === Clutter.KEY_Right || sym === Clutter.KEY_Up) {
                        this.stepValueBy(this._stepValue);
                        return Clutter.EVENT_STOP;
                    }
                    if (sym === Clutter.KEY_Page_Down) {
                        this.stepValueBy(-pageStep);
                        return Clutter.EVENT_STOP;
                    }
                    if (sym === Clutter.KEY_Page_Up) {
                        this.stepValueBy(pageStep);
                        return Clutter.EVENT_STOP;
                    }
                    if (sym === Clutter.KEY_Home) {
                        this.setValueFromAccessible(this._minValue);
                        return Clutter.EVENT_STOP;
                    }
                    if (sym === Clutter.KEY_End) {
                        this.setValueFromAccessible(this._maxValue);
                        return Clutter.EVENT_STOP;
                    }
                    return Clutter.EVENT_PROPAGATE;
                });
            }
        }

        get isDragging() {
            return this._ctrl.isDragging;
        }

        getRange() {
            return {
                min: this._minValue,
                max: this._maxValue,
                step: this._stepValue,
                unit: this._unit,
            };
        }

        getValue() {
            if (this._exactValue !== null)
                return this._exactValue;
            return fractionToValue(this._fraction, this._minValue, this._maxValue, this._quantizeStep);
        }

        setExactValue(val, valueText = null) {
            const nextVal = Number.isFinite(val)
                ? clamp(Math.round(val * 1000) / 1000, this._minValue, this._maxValue)
                : null;
            this._exactValue = nextVal;
            if (valueText !== null && valueText !== undefined)
                this._valueText = `${valueText}`;
            this._syncAccessibleName();
        }

        getAccessibleValueText() {
            if (this._valueText)
                return this._valueText;
            return `${this.getValue()}${this._unit}`;
        }

        setRange(min, max, step = null, unit = null, quantizeStep = null) {
            const nextMin = Number.isFinite(min) ? min : this._minValue;
            const nextMax = Number.isFinite(max) && max > nextMin ? max : nextMin + 100;
            const nextStep = Number.isFinite(step) && step > 0 ? step : this._stepValue;
            const nextUnit = unit !== null && unit !== undefined ? `${unit}` : this._unit;
            const nextQuant = Number.isFinite(quantizeStep) && quantizeStep > 0 ? quantizeStep : this._quantizeStep;
            if (
                nextMin === this._minValue
                && nextMax === this._maxValue
                && nextStep === this._stepValue
                && nextUnit === this._unit
                && nextQuant === this._quantizeStep
            )
                return;
            this._minValue = nextMin;
            this._maxValue = nextMax;
            this._stepValue = nextStep;
            this._unit = nextUnit;
            this._quantizeStep = nextQuant;
            this._syncAccessibleName();
        }

        stepValueBy(delta) {
            if (!this._interactive || this._ctrl.isDisabled || !Number.isFinite(delta))
                return false;
            const nextVal = stepNumericValue(this.getValue(), delta, this._minValue, this._maxValue);
            return this.setValueFromAccessible(nextVal);
        }

        setValueFromAccessible(val) {
            if (!this._interactive || this._ctrl.isDisabled || !Number.isFinite(val))
                return false;
            const clampedVal = clamp(Math.round(val), this._minValue, this._maxValue);
            const frac = valueToFraction(clampedVal, this._minValue, this._maxValue);
            this._pendingExact = clampedVal;
            try {
                this._ctrl.setTo(frac);
            } finally {
                this._pendingExact = null;
            }
            this.setExactValue(clampedVal);
            return true;
        }

        setAccessibleValue(text) {
            const s = `${text ?? ''}`;
            if (s === this._valueText)
                return;
            this._valueText = s;
            this._syncAccessibleName();
        }

        _syncAccessibleName() {
            const valTxt = this.getAccessibleValueText();
            const fmtBound = n => (Math.abs(n) >= 1000 ? Math.round(n).toLocaleString('en-US') : `${n}`);
            const rangeTxt = `${fmtBound(this._minValue)}–${fmtBound(this._maxValue)}${this._unit}`;
            const next = `${this._baseName}: ${valTxt} (${rangeTxt})`;
            if (this.accessible_name !== next)
                this.accessible_name = next;
            if (this._accessible) {
                const desc = `Range ${rangeTxt}, step ${fmtBound(this._stepValue)}${this._unit}`;
                try { this._accessible.set_description(desc); } catch {}
                try { this._accessible.notify('accessible-value'); } catch {}
            }
        }

        setDisabled(disabled) {
            const dis = Boolean(disabled);
            if (this._ctrl.isDisabled === dis)
                return;
            this._ctrl.setDisabled(dis);
            if (this._interactive) {
                if (this.reactive !== !dis)
                    this.reactive = !dis;
                if (this.can_focus !== !dis)
                    this.can_focus = !dis;
                if (this.has_style_pseudo_class('insensitive') !== dis)
                    this.change_style_pseudo_class('insensitive', dis);
            }
        }

        setValues(fraction, marker = null, palette = null, valueText = null, exactValue = undefined) {
            if (this._ctrl.isDragging)
                return;
            const f = clamp(Number.isFinite(fraction) ? fraction : 0, 0, 1);
            const m = marker === null || marker === undefined ? null : clamp(marker, 0, 1);
            const pal = palette ?? this._palette;
            const nextExact = exactValue === undefined
                ? null
                : (Number.isFinite(exactValue) ? clamp(Math.round(exactValue * 1000) / 1000, this._minValue, this._maxValue) : null);
            const exactChanged = nextExact !== this._exactValue;
            this._exactValue = nextExact;
            if (valueText !== null)
                this.setAccessibleValue(valueText);
            if (!exactChanged && Math.abs(f - this._fraction) < 0.002 && m === this._marker && pal === this._palette)
                return;
            this._fraction = f;
            this._ctrl.setExternalFraction(f);
            this._marker = m;
            this._palette = pal;
            this._syncAccessibleName();
            this.queue_repaint();
        }

        _draw() {
            const cr = this.get_context();
            try {
                const [w, h] = this.get_surface_size();
                if (w <= 0 || h <= 0)
                    return;
                const pad = this._interactive ? 4 : 0;
                const trackH = Math.max(4, h - pad * 2);
                const y = (h - trackH) / 2;
                const r = trackH / 2;

                roundedRect(cr, 0, y, w, trackH, r);
                cr.setSourceRGBA(1, 1, 1, 0.11);
                cr.fill();

                const fillW = Math.max(this._fraction > 0.005 ? trackH : 0, w * this._fraction);
                if (fillW > 0) {
                    roundedRect(cr, 0, y, fillW, trackH, r);
                    const grad = new Cairo.LinearGradient(0, 0, w, 0);
                    if (this._palette === 'fire') {
                        grad.addColorStopRGBA(0, 0.96, 0.62, 0.24, 0.95);
                        grad.addColorStopRGBA(1, 0.94, 0.36, 0.34, 0.95);
                    } else if (this._palette === 'rgb') {
                        grad.addColorStopRGBA(0, 0.55, 0.36, 0.96, 0.95);
                        grad.addColorStopRGBA(1, 0.13, 0.83, 0.93, 0.95);
                    } else if (this._palette === 'muted') {
                        grad.addColorStopRGBA(0, 0.56, 0.72, 0.88, 0.65);
                        grad.addColorStopRGBA(1, 0.30, 0.58, 0.88, 0.78);
                    } else {
                        grad.addColorStopRGBA(0, 0.13, 0.83, 0.93, 0.95);
                        grad.addColorStopRGBA(1, 0.23, 0.51, 0.96, 0.95);
                    }
                    cr.setSource(grad);
                    cr.fill();
                }

                if (this._marker !== null) {
                    const mx = clamp(w * this._marker, 2, w - 2);
                    cr.setSourceRGBA(1, 1, 1, 0.9);
                    cr.setLineWidth(2);
                    cr.moveTo(mx, y - 2);
                    cr.lineTo(mx, y + trackH + 2);
                    cr.stroke();
                }

                if (this._interactive) {
                    const kx = clamp(w * this._fraction, trackH / 2, w - trackH / 2);
                    cr.arc(kx, h / 2, trackH / 2 + 2, 0, Math.PI * 2);
                    cr.setSourceRGBA(0.05, 0.08, 0.14, 0.65);
                    cr.fill();
                    cr.arc(kx, h / 2, trackH / 2 + 0.5, 0, Math.PI * 2);
                    cr.setSourceRGBA(1, 1, 1, 0.96);
                    cr.fill();
                }
            } finally {
                cr.$dispose();
            }
        }
    });

    _dragBarClasses.set(UID, HwDragBar);
    return HwDragBar;
}
