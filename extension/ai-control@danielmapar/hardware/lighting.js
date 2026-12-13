// AI Fedora Control Center — Hardware Sub-tab C: AlienFX Lighting.
// Zero static sibling imports: receives widgets & HwDragBar via factory opts.

import Clutter from 'gi://Clutter';
import St from 'gi://St';

const VERT = Clutter.Orientation.VERTICAL;

// Synchronized 1:1 with crates/hardware/src/protocol.rs::normalize_color
const LIGHT_PRESETS = [
    [
        {name: 'Cyan', hex: '00d4ff'},
        {name: 'Cobalt', hex: '3b7cf5'},
        {name: 'Violet', hex: '8e5cf6'},
        {name: 'Crimson', hex: 'ff2a44'},
    ],
    [
        {name: 'Emerald', hex: '28e070'},
        {name: 'Amber', hex: 'ff9d2e'},
        {name: 'Ember', hex: 'ff3300'},
        {name: 'White', hex: 'f0f6ff'},
    ],
];

const LIGHT_MODES = [
    {key: 'static', label: 'Static'},
    {key: 'breathing', label: 'Breathe'},
    {key: 'wave', label: 'Wave'},
    {key: 'pulse', label: 'Pulse'},
    {key: 'nightrider', label: 'Rider'},
    {key: 'laser', label: 'Laser'},
];

export function createLightingPane({
    widgets,
    HwDragBar,
    sendCmd,
    scheduleFit,
    scrollIntoView,
}) {
    const {
        ALIGN, clamp, makeDrawer, setBtnEnabled, setChecked, setLabel,
        setText, setVisible,
    } = widgets;

    const pane = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-pane', visible: false});
    let lastSnap = null;
    let lastReadOnly = false;

    // 1. Primary Lighting Card (spaced header + uniform 4x2 color grid + Brightness)
    const colorCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card'});
    const colorHead = new St.BoxLayout({
        style_class: 'ac-hw-card-head',
        x_expand: true,
        y_align: ALIGN.CENTER,
    });
    colorHead.add_child(new St.Label({
        text: 'AlienFX Lighting',
        style_class: 'ac-hw-card-title',
        x_expand: true,
        y_align: ALIGN.CENTER,
    }));
    const colorCurLbl = new St.Label({text: '#00D4FF', style_class: 'ac-hw-card-sub', y_align: ALIGN.CENTER});
    const powerLightBtn = new St.Button({
        label: 'On',
        style_class: 'ac-hw-chip ac-hw-chip-cyan',
        toggle_mode: true,
        can_focus: true,
        y_align: ALIGN.CENTER,
        accessible_name: 'Toggle AlienFX lighting power',
    });
    powerLightBtn.connect('key-focus-in', () => scrollIntoView?.(colorCard));
    powerLightBtn.connect('clicked', () => {
        const isStealth = Boolean(lastSnap?.lights?.stealth_off ?? lastSnap?.lights?.stealth);
        sendCmd(['light', isStealth ? 'on' : 'off']);
    });
    colorHead.add_child(colorCurLbl);
    colorHead.add_child(powerLightBtn);
    colorCard.add_child(colorHead);

    const swatchBtns = new Map();
    for (const rowDef of LIGHT_PRESETS) {
        const row = new St.BoxLayout({style_class: 'ac-hw-swatch-row', x_expand: true});
        if (row.layout_manager)
            row.layout_manager.homogeneous = true;
        for (const sw of rowDef) {
            const btn = new St.Button({
                style_class: 'ac-hw-swatch',
                toggle_mode: true,
                x_expand: true,
                can_focus: true,
                accessible_name: `AlienFX color ${sw.name}`,
            });
            const inner = new St.BoxLayout({style_class: 'ac-hw-swatch-inner', x_align: ALIGN.CENTER, y_align: ALIGN.CENTER});
            const dot = new St.Widget({
                style_class: 'ac-hw-swatch-dot',
                style: `background-color: #${sw.hex};`,
                y_align: ALIGN.CENTER,
            });
            inner.add_child(dot);
            inner.add_child(new St.Label({text: sw.name, y_align: ALIGN.CENTER}));
            btn.set_child(inner);
            btn.connect('key-focus-in', () => scrollIntoView?.(row));
            btn.connect('clicked', () => sendCmd(['light', 'set', sw.hex]));
            row.add_child(btn);
            swatchBtns.set(sw.hex, btn);
        }
        colorCard.add_child(row);
    }

    // Brightness slider inside primary Lighting card
    const brightHead = new St.BoxLayout({style_class: 'ac-hw-power-row', x_expand: true, y_align: ALIGN.CENTER});
    brightHead.add_child(new St.Label({text: 'Brightness', style_class: 'ac-hw-power-label', x_expand: true}));
    const brightLbl = new St.Label({text: '80%', style_class: 'ac-hw-power-val'});
    brightHead.add_child(brightLbl);
    colorCard.add_child(brightHead);

    let localBright = 80;
    const brightRow = new St.BoxLayout({style_class: 'ac-hw-slider-row', x_expand: true, y_align: ALIGN.CENTER});
    const bMinus = new St.Button({
        label: '−',
        style_class: 'ac-hw-step-btn',
        can_focus: true,
        accessible_name: 'Decrease AlienFX brightness',
    });
    const bPlus = new St.Button({
        label: '+',
        style_class: 'ac-hw-step-btn',
        can_focus: true,
        accessible_name: 'Increase AlienFX brightness',
    });
    bMinus.connect('key-focus-in', () => scrollIntoView?.(brightRow));
    bPlus.connect('key-focus-in', () => scrollIntoView?.(brightRow));

    const brightBar = new HwDragBar({
        interactive: true,
        palette: 'rgb',
        accessibleName: 'AlienFX brightness slider',
        minValue: 0,
        maxValue: 100,
        stepValue: 5,
        unit: '%',
        stepFraction: 0.05,
        pageFraction: 0.15,
        onFocus: () => scrollIntoView?.(brightRow),
        onPreview: f => {
            localBright = Math.round(f * 100);
            setText(brightLbl, `${localBright}%`);
            brightBar.setAccessibleValue(`${localBright}%`);
        },
        onCommit: f => {
            localBright = Math.round(f * 100);
            sendCmd(['light', 'brightness', `${localBright}`]);
        },
    });
    const stepBright = d => {
        localBright = clamp(localBright + d, 0, 100);
        setText(brightLbl, `${localBright}%`);
        brightBar.setValues(localBright / 100, null, 'rgb', `${localBright}%`);
        sendCmd(['light', 'brightness', `${localBright}`]);
    };
    bMinus.connect('clicked', () => stepBright(-10));
    bPlus.connect('clicked', () => stepBright(10));
    brightRow.add_child(bMinus);
    brightRow.add_child(brightBar);
    brightRow.add_child(bPlus);
    colorCard.add_child(brightRow);
    pane.add_child(colorCard);

    // 2. Collapsed Effects & Zones Drawer (inner controls skipped on 1 Hz ticks until opened!)
    let syncFxDrawer = () => {};
    const fxDrawer = makeDrawer('Effects & Zones', {
        summary: 'Static · Zones',
        onFocus: btn => scrollIntoView?.(btn),
        onToggle: open => {
            if (open && lastSnap)
                syncFxDrawer(lastSnap, lastReadOnly);
            scheduleFit?.();
        },
    });
    const fxCard = new St.BoxLayout({orientation: VERT, style_class: 'ac-hw-card'});

    const zoneRow = new St.BoxLayout({style_class: 'ac-hw-pill-row', x_expand: true});
    const makeZoneBtn = (label, key) => {
        const b = new St.Button({
            label,
            style_class: 'ac-hw-chip ac-hw-chip-cyan',
            toggle_mode: true,
            x_expand: true,
            can_focus: true,
            accessible_name: `AlienFX zone ${label}`,
        });
        b.connect('key-focus-in', () => scrollIntoView?.(zoneRow));
        b.connect('clicked', () => {
            const l = lastSnap?.lights ?? {};
            const cur = key === 'keyboard'
                ? l.keyboard_on
                : key === 'chassis' ? l.chassis_on : (l.power_button_on ?? l.power_btn_on);
            sendCmd(['light', 'zone', key, cur ? 'off' : 'on']);
        });
        return b;
    };
    const zKbdBtn = makeZoneBtn('Keyboard', 'keyboard');
    const zChassisBtn = makeZoneBtn('Chassis', 'chassis');
    const zPowerBtn = makeZoneBtn('Power Btn', 'power');
    zoneRow.add_child(zKbdBtn);
    zoneRow.add_child(zChassisBtn);
    zoneRow.add_child(zPowerBtn);
    fxCard.add_child(zoneRow);

    const fxRow1 = new St.BoxLayout({style_class: 'ac-hw-pill-row', x_expand: true});
    const fxRow2 = new St.BoxLayout({style_class: 'ac-hw-pill-row', x_expand: true});
    const fxBtns = new Map();
    LIGHT_MODES.forEach((m, idx) => {
        const b = new St.Button({
            label: m.label,
            style_class: 'ac-hw-chip ac-hw-chip-cyan',
            toggle_mode: true,
            x_expand: true,
            can_focus: true,
            accessible_name: `AlienFX effect ${m.label}`,
        });
        b.connect('key-focus-in', () => scrollIntoView?.(fxCard));
        b.connect('clicked', () => sendCmd(['light', 'mode', m.key]));
        (idx < 3 ? fxRow1 : fxRow2).add_child(b);
        fxBtns.set(m.key, b);
    });
    fxCard.add_child(fxRow1);
    fxCard.add_child(fxRow2);

    const speedRow = new St.BoxLayout({style_class: 'ac-hw-pill-row', x_expand: true, visible: false});
    const speedBtns = new Map();
    for (const sp of [{label: 'Slow', val: 25}, {label: 'Medium', val: 55}, {label: 'Fast', val: 90}]) {
        const b = new St.Button({
            label: sp.label,
            style_class: 'ac-hw-chip ac-hw-chip-cyan',
            toggle_mode: true,
            x_expand: true,
            can_focus: true,
            accessible_name: `AlienFX speed ${sp.label}`,
        });
        b.connect('key-focus-in', () => scrollIntoView?.(speedRow));
        b.connect('clicked', () => sendCmd(['light', 'speed', `${sp.val}`]));
        speedRow.add_child(b);
        speedBtns.set(sp.val, b);
    }
    fxCard.add_child(speedRow);

    const fxCtrlLbl = new St.Label({text: '', style_class: 'ac-hw-card-sub'});
    fxCard.add_child(fxCtrlLbl);
    fxDrawer.body.add_child(fxCard);
    pane.add_child(fxDrawer.box);

    syncFxDrawer = (snap, readOnly) => {
        const l = snap.lights ?? {};
        const lDisabled = readOnly || !l.available;

        setChecked(zKbdBtn, Boolean(l.keyboard_on));
        setBtnEnabled(zKbdBtn, !lDisabled && Boolean(l.keyboard_present));
        setChecked(zChassisBtn, Boolean(l.chassis_on));
        setBtnEnabled(zChassisBtn, !lDisabled && Boolean(l.chassis_present));
        setChecked(zPowerBtn, Boolean(l.power_button_on ?? l.power_btn_on));
        setBtnEnabled(zPowerBtn, !lDisabled && Boolean(l.chassis_present));

        const activeMode = l.mode || 'static';
        for (const [mk, b] of fxBtns) {
            setChecked(b, activeMode === mk);
            setBtnEnabled(b, !lDisabled);
        }
        setVisible(speedRow, activeMode !== 'static');
        const spd = l.speed ?? 50;
        for (const [val, b] of speedBtns) {
            setChecked(b, Math.abs(spd - val) <= 15);
            setBtnEnabled(b, !lDisabled);
        }

        const ctrls = [];
        if (l.keyboard_present)
            ctrls.push('Keyboard APIv5');
        if (l.chassis_present)
            ctrls.push('AW-ELC APIv4');
        setText(fxCtrlLbl, ctrls.join(' + ') || 'No AlienFX HID detected');
    };

    function update(snap, readOnly) {
        lastSnap = snap;
        lastReadOnly = readOnly;
        const l = snap.lights ?? {};
        const isStealth = Boolean(l.stealth ?? l.stealth_off);
        const lDisabled = readOnly || !l.available;

        setChecked(powerLightBtn, Boolean(l.available) && !isStealth);
        setLabel(powerLightBtn, !l.available ? 'N/A' : (isStealth ? 'Off' : 'On'));
        setBtnEnabled(powerLightBtn, !lDisabled);

        // AC-UI-5: surface missing AlienFX HID directly in header instead of burying in collapsed drawer!
        if (!l.available)
            setText(colorCurLbl, 'No AlienFX HID');
        else
            setText(colorCurLbl, isStealth ? 'Off' : `#${(l.color1 || '00d4ff').toUpperCase()}`);

        for (const [hex, btn] of swatchBtns) {
            setChecked(btn, Boolean(l.available) && !isStealth && (l.color1 || '').toLowerCase() === hex);
            setBtnEnabled(btn, !lDisabled);
        }

        const br = clamp(l.brightness ?? 80, 0, 100);
        if (!brightBar.isDragging) {
            localBright = br;
            setText(brightLbl, `${br}%`);
            brightBar.setValues(br / 100, null, 'rgb', `${br}%`);
        }
        brightBar.setDisabled(lDisabled);
        setBtnEnabled(bMinus, !lDisabled);
        setBtnEnabled(bPlus, !lDisabled);

        const activeMode = l.mode || 'static';
        const modeObj = LIGHT_MODES.find(m => m.key === activeMode);
        fxDrawer.setSummary(!l.available
            ? 'No HID'
            : `${modeObj?.label || 'Static'} · ${isStealth ? 'Off' : `${br}%`}`);

        if (fxDrawer.isOpen())
            syncFxDrawer(snap, readOnly);
    }

    return {
        pane,
        update,
        colorCurLbl,
        powerLightBtn,
        destroy() {},
    };
}
