// AI Fedora Control Center — Pure slider drag state machine & unified fan RPM ceiling.
// Zero GI imports so unit tests can run directly under standalone `gjs -m`.

export const MIN_FAN_RPM_CEILING = 5500;
export const MIN_FAN_TARGET_RPM = 1200;
export const FAN_RPM_STEP = 100;

export function clampFrac(v) {
    if (!Number.isFinite(v))
        return 0;
    return Math.min(1, Math.max(0, v));
}

// Single authoritative linear range conversion shared by dragbar Atk.Value, fan-card, and drag controller (R2-18).
export function valueToFraction(value, min, max) {
    const lo = Number.isFinite(min) ? min : 0;
    const hi = Number.isFinite(max) && max > lo ? max : lo + 100;
    const v = Number.isFinite(value) ? value : lo;
    return clampFrac((v - lo) / (hi - lo));
}

// R5-09: Direct step-and-clamp shared 1:1 by keyboard arrow/Page keys and -/+ buttons (zero extra grid drift).
export function stepNumericValue(current, delta, min, max) {
    const lo = Number.isFinite(min) ? min : 0;
    const hi = Number.isFinite(max) && max > lo ? max : lo + 100;
    const cur = Number.isFinite(current) ? current : lo;
    const d = Number.isFinite(delta) ? delta : 0;
    return Math.min(hi, Math.max(lo, Math.round((cur + d) * 1000) / 1000));
}

export function fractionToValue(frac, min, max, quantizeStep = 1) {
    const lo = Number.isFinite(min) ? min : 0;
    const hi = Number.isFinite(max) && max > lo ? max : lo + 100;
    const f = clampFrac(frac);
    if (f >= 1)
        return Math.round(hi * 1000) / 1000;
    if (f <= 0)
        return Math.round(lo * 1000) / 1000;
    const raw = lo + f * (hi - lo);
    const clamped = Math.min(hi, Math.max(lo, raw));
    if (Number.isFinite(quantizeStep) && quantizeStep > 0) {
        const snapped = Math.round((clamped - lo) / quantizeStep) * quantizeStep + lo;
        return Math.min(hi, Math.max(lo, Math.round(snapped * 1000) / 1000));
    }
    return Math.round(clamped * 100) / 100;
}

// Single authoritative RPM ceiling used by drag preview, drag commit, -/+ buttons, Atk.Value, and telemetry sync.
export function fanRpmCeiling(entry, targetRpm = 0) {
    const obs = Number(entry?.observedMax || entry?.observed_max_rpm || 0);
    const hw = Number(entry?.hw_max_rpm || 0);
    const tgt = Number(targetRpm || entry?.targetRpm || entry?.target_rpm || 0);
    return Math.max(obs, hw, tgt, MIN_FAN_RPM_CEILING);
}

// R4-08: Single canonical RPM quantization — never rounds above ceiling and preserves existing in-range targets cleanly.
export function clampFanRpm(rpm, ceiling) {
    const maxRpm = Math.max(MIN_FAN_TARGET_RPM, Math.round(Number(ceiling) || MIN_FAN_RPM_CEILING));
    const n = Number(rpm);
    if (!Number.isFinite(n))
        return MIN_FAN_TARGET_RPM;
    return Math.min(maxRpm, Math.max(MIN_FAN_TARGET_RPM, Math.round(n)));
}

export function quantizeFanRpm(rpm, ceiling) {
    const maxRpm = Math.max(MIN_FAN_TARGET_RPM, Math.round(Number(ceiling) || MIN_FAN_RPM_CEILING));
    const clamped = clampFanRpm(rpm, maxRpm);
    if (clamped >= maxRpm)
        return maxRpm;
    if (clamped <= MIN_FAN_TARGET_RPM)
        return MIN_FAN_TARGET_RPM;
    const snapped = Math.round((clamped - MIN_FAN_TARGET_RPM) / FAN_RPM_STEP) * FAN_RPM_STEP + MIN_FAN_TARGET_RPM;
    return Math.min(maxRpm, Math.max(MIN_FAN_TARGET_RPM, snapped));
}

export function rpmToFraction(entry, rpm) {
    const ceiling = fanRpmCeiling(entry, rpm);
    return valueToFraction(clampFanRpm(rpm, ceiling), MIN_FAN_TARGET_RPM, ceiling);
}

export function fractionToTargetRpm(entry, frac, currentTargetRpm = 0) {
    const ceiling = fanRpmCeiling(entry, currentTargetRpm);
    return fractionToValue(frac, MIN_FAN_TARGET_RPM, ceiling, FAN_RPM_STEP);
}

// Stage-captured pointer drag state machine (prevents sticky-drag lockup when releasing off the 20px bar).
export function createDragController({
    getGeometry,
    onFractionChange = () => {},
    onPreview = null,
    onCommit = null,
    attachStageCapture = null,
    detachStageCapture = null,
} = {}) {
    let dragging = false;
    let disabled = false;
    let fraction = 0;
    let stageHandle = null;

    function computeFractionFromX(eventX) {
        const geom = getGeometry();
        if (!geom || geom.width <= 2)
            return null;
        return clampFrac((eventX - geom.x) / geom.width);
    }

    function detachCapture() {
        if (stageHandle !== null) {
            const h = stageHandle;
            stageHandle = null;
            detachStageCapture?.(h);
        }
    }

    function finishDrag(commit, eventX = null) {
        if (!dragging)
            return false;
        dragging = false;
        detachCapture();
        if (eventX !== null) {
            const next = computeFractionFromX(eventX);
            if (next !== null) {
                fraction = next;
                onFractionChange(fraction);
                onPreview?.(fraction);
            }
        }
        if (commit)
            onCommit?.(fraction);
        return true;
    }

    function handleStageEvent(eventType, eventX, button = 1) {
        if (!dragging)
            return false;
        if (disabled) {
            finishDrag(false, null);
            return false;
        }
        if (eventType === 'motion') {
            const next = computeFractionFromX(eventX);
            if (next !== null) {
                fraction = next;
                onFractionChange(fraction);
                onPreview?.(fraction);
            }
            return true;
        }
        if (eventType === 'button-release' && (button === 1 || button === 0)) {
            finishDrag(true, eventX);
            return true;
        }
        return false;
    }

    function startDrag(eventX) {
        if (disabled)
            return false;
        dragging = true;
        const next = computeFractionFromX(eventX);
        if (next !== null) {
            fraction = next;
            onFractionChange(fraction);
            onPreview?.(fraction);
        }
        if (stageHandle === null && attachStageCapture)
            stageHandle = attachStageCapture(handleStageEvent);
        return true;
    }

    function stepBy(deltaFrac) {
        if (disabled)
            return false;
        fraction = clampFrac(fraction + deltaFrac);
        onFractionChange(fraction);
        onPreview?.(fraction);
        onCommit?.(fraction);
        return true;
    }

    function setTo(targetFrac) {
        if (disabled)
            return false;
        fraction = clampFrac(targetFrac);
        onFractionChange(fraction);
        onPreview?.(fraction);
        onCommit?.(fraction);
        return true;
    }

    return {
        get isDragging() { return dragging; },
        get isDisabled() { return disabled; },
        get fraction() { return fraction; },
        setExternalFraction(f) {
            if (!dragging)
                fraction = clampFrac(f);
        },
        setDisabled(val) {
            const next = Boolean(val);
            if (next === disabled)
                return;
            disabled = next;
            if (disabled && dragging)
                finishDrag(false, null);
        },
        startDrag,
        onMotion(eventX) {
            return handleStageEvent('motion', eventX);
        },
        onRelease(eventX, button = 1) {
            return handleStageEvent('button-release', eventX, button);
        },
        stepBy,
        setTo,
        destroy() {
            dragging = false;
            detachCapture();
        },
    };
}
