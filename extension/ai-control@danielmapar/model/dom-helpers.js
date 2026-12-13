// AI Fedora Control Center — Pure zero-GI DOM mutation guards, formatters & viewport helpers.
// Imported directly by both GNOME Shell (via ui.js -> widgets) and standalone GJS unit tests.

export const clamp = (v, lo, hi) => Math.min(hi, Math.max(lo, v));
export const num = v => (v === null || v === undefined || v === '' ? NaN : Number(v));

export function setClass(actor, cls) {
    if (!actor)
        return false;
    const next = `${cls ?? ''}`;
    if (actor.style_class !== next) {
        actor.style_class = next;
        return true;
    }
    return false;
}

export function setStyleFlag(actor, cls, enabled) {
    if (!actor || typeof actor.has_style_class_name !== 'function')
        return false;
    const on = Boolean(enabled);
    const has = actor.has_style_class_name(cls);
    if (on && !has) {
        actor.add_style_class_name(cls);
        return true;
    }
    if (!on && has) {
        actor.remove_style_class_name(cls);
        return true;
    }
    return false;
}

export function setText(label, txt) {
    if (!label)
        return false;
    const next = `${txt ?? ''}`;
    if (label.text !== next) {
        label.text = next;
        return true;
    }
    return false;
}

export function setLabel(btn, txt) {
    if (!btn)
        return false;
    const next = `${txt ?? ''}`;
    if (btn.label !== next) {
        btn.label = next;
        return true;
    }
    return false;
}

export function setVisible(actor, vis) {
    if (!actor)
        return false;
    const b = Boolean(vis);
    if (actor.visible !== b || (!b && typeof actor.get_parent === 'function' && !actor.get_parent())) {
        actor.visible = b;
        return true;
    }
    return false;
}

export function setChecked(btn, checked) {
    if (!btn)
        return false;
    const b = Boolean(checked);
    if (btn.checked !== b) {
        btn.checked = b;
        return true;
    }
    return false;
}

export function setBtnEnabled(btn, enabled) {
    if (!btn)
        return;
    const en = Boolean(enabled);
    if (btn.reactive !== en)
        btn.reactive = en;
    if (btn.can_focus !== en)
        btn.can_focus = en;
    if (typeof btn.has_style_pseudo_class === 'function' && typeof btn.change_style_pseudo_class === 'function') {
        const isInsens = btn.has_style_pseudo_class('insensitive');
        if (isInsens !== !en)
            btn.change_style_pseudo_class('insensitive', !en);
    }
}

export function setChip(chip, text, level) {
    if (!chip)
        return;
    setClass(chip, `ac-chip ac-level-${level}`);
    const kids = chip.get_children();
    if (kids[1])
        setText(kids[1], text);
}

export function scrollActorIntoView(scrollView, actor, pad = 12) {
    if (!scrollView || !actor || !actor.visible)
        return false;
    const adj = scrollView.vadjustment ?? scrollView.get_vscroll_bar?.()?.get_adjustment?.();
    if (!adj)
        return false;
    const [, svY] = scrollView.get_transformed_position();
    const [, svH] = scrollView.get_transformed_size();
    const [, ay] = actor.get_transformed_position();
    const [, ah] = actor.get_transformed_size();
    if (svH <= 2 || ah <= 0)
        return false;

    const topDelta = ay - (svY + pad);
    const botDelta = (ay + ah) - (svY + svH - pad);
    let next = adj.value;
    if (botDelta > 0)
        next = adj.value + botDelta;
    else if (topDelta < 0)
        next = adj.value + topDelta;

    const maxVal = Math.max(0, adj.upper - adj.page_size);
    next = clamp(next, 0, maxVal);
    if (Math.abs(next - adj.value) > 0.5) {
        adj.value = next;
        return true;
    }
    return false;
}

export function clip(v, n = 180) {
    const t = `${v ?? ''}`;
    return t.length > n ? `${t.slice(0, n - 1)}…` : t;
}

export function fmtRpmNum(rpm) {
    const n = num(rpm);
    if (!Number.isFinite(n))
        return '–';
    return Math.round(n).toLocaleString('en-US');
}

export function fmtRpm(rpm) {
    const n = num(rpm);
    if (!Number.isFinite(n))
        return '–';
    return `${Math.round(n).toLocaleString('en-US')} RPM`;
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
