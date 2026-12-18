// Sandboxed headless GNOME Shell 50/51 E2E test harness for AI Fedora Control Center.
// Exercises ALL 3 tabs, visual layout/spacing/truncation/viewport gates, read-only :insensitive
// + can_focus accessibility, keyboard navigation, stale-cache error preservation, hidden-pane
// 0-churn gating, D-Bus Open & OpenTab, live Unix socket IPC, and single-graph ?v=2 hot-reload.

import Atk from 'gi://Atk';
import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import Gio from 'gi://Gio';
import Shell from 'gi://Shell';
import St from 'gi://St';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

const HOME = GLib.get_home_dir();
const SC = `${HOME}/scenarios`;
const OUT = GLib.getenv('AC_OUT');
const LIVE = GLib.getenv('AC_LIVE') === '1';
const REAL_DAEMON = GLib.getenv('AC_REAL_DAEMON') || '';

const log = (...a) => console.log('ACHARNESS', ...a);
const sleep = ms => new Promise(r => GLib.timeout_add(GLib.PRIORITY_DEFAULT, ms, () => {
    r();
    return GLib.SOURCE_REMOVE;
}));
const write = (p, s) => GLib.file_set_contents(p, s);
const readText = p => {
    try {
        return new TextDecoder().decode(GLib.file_get_contents(p)[1]);
    } catch {
        return '';
    }
};
const setScenario = (name, delay = 0.2) => {
    write(`${SC}/current`, name);
    write(`${SC}/delay`, `${delay}`);
};

async function shotActor(name, actor, pad = 14) {
    const [x, y] = actor.get_transformed_position();
    const [w, h] = actor.get_transformed_size();
    if (!(w >= 2 && h >= 2))
        throw new Error(`Screenshot actor '${name}' is empty (${w}x${h})`);
    const mon = Main.layoutManager.primaryMonitor;
    const stageW = Math.floor(global.stage.width);
    const stageH = Math.floor(global.stage.height);
    const minX = Math.max(0, mon ? mon.x : 0);
    const minY = Math.max(0, mon ? mon.y : 0);
    const maxX = Math.min(stageW, mon ? (mon.x + mon.width) : stageW);
    const maxY = Math.min(stageH, mon ? (mon.y + mon.height) : stageH);
    const sx = Math.max(minX, Math.floor(x) - pad);
    const sy = Math.max(minY, Math.floor(y) - pad);
    const right = Math.min(maxX, Math.ceil(x + w) + pad);
    const bottom = Math.min(maxY, Math.ceil(y + h) + pad);
    const sw = Math.max(1, right - sx);
    const sh = Math.max(1, bottom - sy);
    const file = Gio.File.new_for_path(`${OUT}/${name}.png`);
    const stream = file.replace(null, false, Gio.FileCreateFlags.REPLACE_DESTINATION, null);
    const shooter = new Shell.Screenshot();
    await new Promise((resolve, reject) => shooter.screenshot_area(sx, sy, sw, sh, stream, (o, r) => {
        try {
            o.screenshot_area_finish(r);
            resolve();
        } catch (e) {
            reject(e);
        }
    }));
    stream.close(null);
    log('shot', name, sw, sh);
}

function collectLabels(actor, out = []) {
    if (!actor || !actor.visible)
        return out;
    if (actor instanceof St.Label)
        out.push(actor.text ?? '');
    if (actor instanceof St.Button && actor.label)
        out.push(actor.label);
    for (const c of actor.get_children())
        collectLabels(c, out);
    return out;
}

function collectLabelActors(actor, styleFilter = null, out = []) {
    if (!actor || !actor.visible)
        return out;
    if (actor instanceof St.Label && (!styleFilter || (actor.style_class || '').includes(styleFilter)))
        out.push(actor);
    for (const c of actor.get_children())
        collectLabelActors(c, styleFilter, out);
    return out;
}

function findButton(actor, re, includeDisabled = false) {
    if (!actor || !actor.visible)
        return null;
    if (actor instanceof St.Button && (actor.mapped || includeDisabled)) {
        const candidates = [
            (actor.label ?? '').trim(),
            (actor.accessible_name ?? '').trim(),
            collectLabels(actor).join(' ').trim(),
        ].filter(Boolean);
        if (candidates.some(t => re.test(t)))
            return actor;
    }
    for (const c of actor.get_children()) {
        const b = findButton(c, re, includeDisabled);
        if (b)
            return b;
    }
    return null;
}

function findButtonsByClass(actor, cls, out = []) {
    if (!actor || !actor.visible)
        return out;
    if (actor instanceof St.Button && (actor.style_class || '').includes(cls))
        out.push(actor);
    for (const c of actor.get_children())
        findButtonsByClass(c, cls, out);
    return out;
}

function findSliders(actor, out = []) {
    if (!actor || !actor.visible)
        return out;
    if (actor.accessible_role === Atk.Role.SLIDER && actor.reactive && actor.can_focus)
        out.push(actor);
    for (const c of actor.get_children())
        findSliders(c, out);
    return out;
}

function clickBtn(btn) {
    btn.emit('clicked', 1);
}

async function pressKey(vKbd, keyval, shift = false) {
    if (shift) {
        vKbd.notify_keyval(GLib.get_monotonic_time(), Clutter.KEY_Shift_L, Clutter.KeyState.PRESSED);
        await sleep(20);
    }
    vKbd.notify_keyval(GLib.get_monotonic_time(), keyval, Clutter.KeyState.PRESSED);
    await sleep(30);
    vKbd.notify_keyval(GLib.get_monotonic_time(), keyval, Clutter.KeyState.RELEASED);
    if (shift) {
        await sleep(20);
        vKbd.notify_keyval(GLib.get_monotonic_time(), Clutter.KEY_Shift_L, Clutter.KeyState.RELEASED);
    }
    await sleep(60);
}

async function tabUntilFocused(vKbd, matchFn, desc, maxSteps = 32, reverse = false) {
    for (let i = 0; i < maxSteps; i++) {
        const cur = global.stage.get_key_focus();
        if (cur && matchFn(cur))
            return cur;
        await pressKey(vKbd, reverse ? Clutter.KEY_ISO_Left_Tab : Clutter.KEY_Tab, reverse);
    }
    const cur = global.stage.get_key_focus();
    throw new Error(`Keyboard ${reverse ? 'Shift+Tab' : 'Tab'} did not reach ${desc} within ${maxSteps} steps (stuck on ${cur?.accessible_name || cur?.label || cur?.style_class || cur})`);
}

async function pointerClickActor(vPtr, actor) {
    const [x, y] = actor.get_transformed_position();
    const [w, h] = actor.get_transformed_size();
    const cx = x + w / 2;
    const cy = y + h / 2;
    vPtr.notify_absolute_motion(GLib.get_monotonic_time(), cx, cy);
    await sleep(40);
    vPtr.notify_button(GLib.get_monotonic_time(), Clutter.BUTTON_PRIMARY, Clutter.ButtonState.PRESSED);
    await sleep(40);
    vPtr.notify_button(GLib.get_monotonic_time(), Clutter.BUTTON_PRIMARY, Clutter.ButtonState.RELEASED);
    await sleep(100);
}

function isActorInScrollViewport(scrollView, actor, tol = 2) {
    const [, svY] = scrollView.get_transformed_position();
    const [, svH] = scrollView.get_transformed_size();
    const [, ay] = actor.get_transformed_position();
    const [, ah] = actor.get_transformed_size();
    return {
        ok: ay >= svY - tol && (ay + ah) <= (svY + svH + tol),
        actorTop: Math.round(ay),
        actorBottom: Math.round(ay + ah),
        svTop: Math.round(svY),
        svBottom: Math.round(svY + svH),
    };
}

function waitUntil(cond, timeoutMs = 15000, stepMs = 100) {
    return new Promise((resolve, reject) => {
        const start = GLib.get_monotonic_time();
        const tick = () => {
            if (cond()) {
                resolve();
                return GLib.SOURCE_REMOVE;
            }
            if ((GLib.get_monotonic_time() - start) / 1000 >= timeoutMs) {
                reject(new Error(`Timed out after ${timeoutMs}ms`));
                return GLib.SOURCE_REMOVE;
            }
            return GLib.SOURCE_CONTINUE;
        };
        if (!cond())
            GLib.timeout_add(GLib.PRIORITY_DEFAULT, stepMs, tick);
        else
            resolve();
    });
}

export default class HarnessExtension extends Extension {
    enable() {
        this._run().catch(e => {
            logError(e, 'ACHARNESS failed');
            write(`${OUT}/DONE`, `error ${e}`);
        });
    }

    async _load(tag = '1') {
        const mod = await import(`file://${this.path}/ui.js?v=${tag}`);
        const ind = await mod.createIndicator(this, tag);
        Main.panel.addToStatusArea(`${this.uuid}-${tag}`, ind);
        return ind;
    }

    async _run() {
        const results = [];
        const test = async (group, name, fn) => {
            const t0 = GLib.get_monotonic_time();
            try {
                await fn();
                const ms = Math.round((GLib.get_monotonic_time() - t0) / 1000);
                results.push({group, name, status: 'PASS', ms, error: ''});
                log('PASS', `${group} › ${name}`);
            } catch (e) {
                const ms = Math.round((GLib.get_monotonic_time() - t0) / 1000);
                const msg = `${e?.message ?? e}`;
                results.push({group, name, status: 'FAIL', ms, error: msg});
                log('FAIL', `${group} › ${name}:`, msg);
            }
        };
        const assert = (cond, msg) => {
            if (!cond)
                throw new Error(msg);
        };

        await sleep(2200);
        Main.overview.hide();
        await sleep(500);

        const seat = global.stage.get_context().get_backend().get_default_seat();
        const vKbd = seat.create_virtual_device(Clutter.InputDeviceType.KEYBOARD_DEVICE);
        const vPtr = seat.create_virtual_device(Clutter.InputDeviceType.POINTER_DEVICE);

        let ind = await this._load('1');
        await sleep(600);

        const menu = () => ind.menu.actor;
        const open = () => ind.menu.open(false);
        const close = () => ind.menu.close(false);
        const updRuns = () => (readText(`${SC}/updater-runs.log`).match(/^start/gm) ?? []).length;
        const hwActions = () => readText(`${SC}/hw-actions.log`).trim().split('\n').filter(Boolean);
        const termActions = () => readText(`${SC}/actions.log`).trim().split('\n').filter(Boolean);

        if (LIVE) {
            await test('Live Integration', 'Real Rust updater + direct Unix socket hardware stream into GNOME Shell 51', async () => {
                open();
                await waitUntil(() => !ind._updLoading && (Boolean(ind._updError) || (ind._updSnap && (ind._updSnap.results?.length ?? 0) >= 20)), 60000, 250);
                assert(!ind._updError, `Live updater error: ${ind._updError}`);
                await sleep(500);
                await shotActor('live-01-updates', menu());
                assert(ind._updSnap.results.length >= 20, 'Expected >=20 live updater results');

                ind.selectTab('hardware');
                await sleep(1200);
                await shotActor('live-02-hardware-cooling', menu());
                assert(ind._hwSnap !== null, 'Expected live hardware snapshot');

                const perfBtn = findButton(menu(), /^Performance$/);
                assert(perfBtn !== null, 'Performance sub-tab missing');
                clickBtn(perfBtn);
                await sleep(400);
                await shotActor('live-03-hardware-perf', menu());

                const lightBtn = findButton(menu(), /^Lighting$/);
                assert(lightBtn !== null, 'Lighting sub-tab missing');
                clickBtn(lightBtn);
                await sleep(400);
                await shotActor('live-04-hardware-lights', menu());

                ind.selectTab('optimize');
                await sleep(600);
                await shotActor('live-05-optimize', menu());
                const optTxt = collectLabels(menu()).join(' ');
                assert(optTxt.includes('NVMe Storage') && optTxt.includes('Low-Latency Mode'), 'Optimize tab missing live sections');
                close();
                await sleep(300);
            });
            ind.destroy();
            await sleep(400);
            write(`${OUT}/e2e-results.json`, JSON.stringify(results, null, 2));
            write(`${OUT}/DONE`, results.some(r => r.status === 'FAIL') ? 'checks failed' : 'ok');
            return;
        }

        // 1. Startup cached snapshot & zero background polling
        await test('Startup & Lifecycle', 'Cached snapshots populate badge with zero engine runs', async () => {
            assert(ind._updSnap !== null, 'Expected cached updater snapshot loaded at startup');
            assert(ind._panelBadge.visible === true, 'Expected amber panel badge visible from updates-dirty cache');
            assert(updRuns() === 0, `Expected 0 updater runs before menu open, got ${updRuns()}`);
            assert(ind._hwProc === null && ind._hwConn === null, 'Expected zero hardware stream when menu is closed');
            await shotActor('00-panel-badge', Main.panel.statusArea[`${this.uuid}-1`], 6);
        });

        // 2. Tab 1 — Updates (4-category view, accurate counts, single Reboot banner, stale-cache error preservation)
        await test('Tab 1: Updates', 'Streams NDJSON into calm 4-category view, expands inline, and verifies overflow indicator', async () => {
            setScenario('stream', 0.2);
            ind._lastUpdFetchMs = 0;
            open();
            await waitUntil(() => !ind._updLoading && (ind._updSnap?.pending?.length ?? 0) === 0, 10000);
            await sleep(400);
            assert(ind._updatesTab.actor.visible === true
                && ind._hardwareTab.actor.visible === false
                && ind._optimizeTab.actor.visible === false,
                'Only active Updates tab may be visible on initial open');
            await shotActor('01-updates-healthy', menu());
            const txt = collectLabels(menu()).join(' ');
            assert(txt.includes('All up to date'), `Expected 'All up to date', got: ${txt.slice(0, 220)}`);
            assert(txt.includes('System & Drivers') && txt.includes('Apps & Runtimes')
                && txt.includes('Git Repositories') && txt.includes('AI Tools & Skills'),
                `Missing 4 category rows: ${txt.slice(0, 260)}`);
            assert(ind._hwStreamActive === true, 'Expected live hardware stream active while menu open');

            // Expand Apps & Runtimes (>6 items) to verify '… and N more' overflow line
            const appsRow = findButton(menu(), /Apps & Runtimes/);
            assert(appsRow !== null, 'Apps & Runtimes row not found');
            clickBtn(appsRow);
            await sleep(250);
            assert(collectLabels(menu()).some(l => /… and \d+ more/.test(l)), 'Expected … and N more overflow row for Apps & Runtimes');
            clickBtn(appsRow);
            await sleep(150);

            // Expand Git Repositories row inline
            const repoRow = findButton(menu(), /Git Repositories/);
            assert(repoRow !== null, 'Git Repositories expandable row not found');
            clickBtn(repoRow);
            await sleep(300);
            const expTxt = collectLabels(menu()).join(' ');
            assert(expTxt.includes('26 Desktop/Workspace') || expTxt.includes('26/26 synced'), 'Expanded repo notes missing');
            await shotActor('02-updates-expanded', menu());
            clickBtn(repoRow);
            await sleep(200);
        });

        await test('Tab 1: Updates', 'Daily timer validates, saves, changes, pauses and restores local time', async () => {
            const drawer = findButton(menu(), /^More Actions$/);
            const status = text => collectLabels(menu()).includes(text);
            const adjust = (re, count) => {
                const button = findButton(menu(), re);
                for (let i = 0; i < count; i++)
                    clickBtn(button);
            };
            const before = updRuns();
            clickBtn(drawer);
            await waitUntil(() => status('Automatic updates are off'), 3000);
            assert(status('09:00'), 'expected the default local time');
            adjust(/15 minutes earlier/, 37);
            assert(status('23:45'), 'midnight did not wrap backwards');
            adjust(/15 minutes later/, 26);
            assert(status('06:15'), 'midnight did not wrap forwards');
            clickBtn(findButton(menu(), /^Enable$/));
            await waitUntil(() => status('Every day at 06:15 local time'), 3000);
            await sleep(350);
            await shotActor('02b-daily-updates', menu());
            adjust(/15 minutes earlier/, 35);
            clickBtn(findButton(menu(), /^Save$/));
            await waitUntil(() => status('Every day at 21:30 local time'), 3000);
            write(`${SC}/fail-once`, 'restart');
            adjust(/15 minutes later/, 1);
            clickBtn(findButton(menu(), /^Save$/));
            await waitUntil(() => status('Could not verify the schedule. Run ai-control schedule status.'), 3000);
            clickBtn(drawer);
            clickBtn(drawer);
            await waitUntil(() => status('Every day at 21:30 local time'), 3000);
            clickBtn(findButton(menu(), /^Pause$/));
            await waitUntil(() => status('Automatic updates are off'), 3000);
            assert(status('21:30'), 'pause lost the selected time');
            assert(updRuns() === before, 'editing the timer started the updater');
            clickBtn(drawer);
        });

        await test('Tab 1: Updates', 'Accurate repo counts, single Reboot banner, truthful skipped/deferred/partial & stale-cache preservation', async () => {
            setScenario('updates-dirty', 0.1);
            ind.refreshAll(true);
            await waitUntil(() => !ind._updLoading && ind._updSnap?.results?.some(r => r.id === 'dnf' && r.status === 'AVAILABLE'), 8000);
            await sleep(400);
            await shotActor('03-updates-available', menu());
            const txt = collectLabels(menu()).join(' ');
            assert(txt.includes('4 updates ready'), `Expected '4 updates ready' (1 DNF + 2 repos + 1 Claude), got: ${txt.slice(0, 260)}`);
            assert(txt.includes('2 behind'), `Expected '2 behind' chip for Git Repositories, got: ${txt.slice(0, 320)}`);

            // Update All passes --cleanup none --snapshot-file none
            const updAllBtn = findButton(menu(), /^Update All$/);
            assert(updAllBtn !== null, 'Update All button not found');
            clickBtn(updAllBtn);
            await sleep(350);
            const tLogs = termActions();
            assert(tLogs.length >= 1
                && tLogs[tLogs.length - 1].includes('--cleanup|none')
                && tLogs[tLogs.length - 1].includes('--snapshot-file|none'),
                `Update All must pass --cleanup none --snapshot-file none, got: ${tLogs.join(' ; ')}`);

            // AC-UI-4: Single Reboot banner when avail === 0 && reboot_required
            setScenario('reboot', 0.1);
            ind._lastUpdFetchMs = 0;
            open();
            await waitUntil(() => !ind._updLoading && ind._updSnap?.reboot_required === true, 8000);
            await sleep(350);
            const rebLabels = collectLabels(menu());
            const rebootHeadings = rebLabels.filter(t => /^Reboot [Rr]ecommended$/.test(t.trim()));
            assert(rebootHeadings.length === 1,
                `Expected strictly ONE Reboot banner when 0 updates available, found ${rebootHeadings.length}: ${JSON.stringify(rebootHeadings)}`);
            assert(rebLabels.some(t => t.includes('Kernel 7.3.9')), 'Reboot reason must appear inside the single amber hero card');
            await shotActor('04-updates-reboot', menu());

            // AC-UI-2: Skipped check -> Check incomplete (never All up to date)
            setScenario('skipped', 0.1);
            ind.refreshAll(true);
            await waitUntil(() => !ind._updLoading && ind._updSnap?.results?.some(r => r.status === 'SKIPPED'), 8000);
            await sleep(250);
            const skipTxt = collectLabels(menu()).join(' ');
            assert(skipTxt.includes('Check incomplete') && !skipTxt.includes('All up to date'),
                `Skipped check must show Check incomplete: ${skipTxt.slice(0, 240)}`);

            // AC-UI-2: Deferred running IDE -> Close app to update (never Reboot)
            setScenario('deferred-ide', 0.1);
            ind.refreshAll(true);
            await waitUntil(() => !ind._updLoading && ind._updSnap?.results?.some(r => r.status === 'DEFERRED'), 8000);
            await sleep(250);
            const defTxt = collectLabels(menu()).join(' ');
            assert(defTxt.includes('Close app to update') && !defTxt.includes('Reboot'),
                `Deferred running IDE must show Close app to update: ${defTxt.slice(0, 240)}`);

            // R2-12: Partial skipped repos (1 updated + 3 skipped) -> Partial completion / 3 skipped (never All up to date!)
            setScenario('partial-skipped-repos', 0.1);
            ind.refreshAll(true);
            await waitUntil(() => !ind._updLoading && ind._updSnap?.repos_skipped === 3, 8000);
            await sleep(250);
            const partTxt = collectLabels(menu()).join(' ');
            assert(partTxt.includes('Partial completion') && partTxt.includes('3 skipped') && !partTxt.includes('All up to date'),
                `R2-12: Partial skipped repos must show Partial completion & 3 skipped, got: ${partTxt.slice(0, 300)}`);
            assert(ind._cachedUpdBadge === 'warn', `Partial skipped repos badge must warn, got: ${ind._cachedUpdBadge}`);

            // AC-UI-3: Failed/locked refresh preserves cached snapshot & NEVER advances timestamp
            setScenario('healthy', 0.1);
            ind.refreshAll(true);
            await waitUntil(() => !ind._updLoading && collectLabels(menu()).includes('All up to date'), 8000);
            const savedFetchMs = ind._lastUpdFetchMs;
            assert(savedFetchMs > 0, 'Healthy check must record fetch timestamp');
            await sleep(150);
            setScenario('locked', 0.1);
            ind.refreshAll(true);
            await waitUntil(() => !ind._updLoading && Boolean(ind._updError), 8000);
            await sleep(250);
            assert(ind._lastUpdFetchMs === savedFetchMs,
                `Locked refresh must NOT advance timestamp (${savedFetchMs} vs ${ind._lastUpdFetchMs})`);
            const staleTxt = collectLabels(menu()).join(' ');
            assert(staleTxt.includes('Showing Cached Results') && staleTxt.includes('already running'),
                `Expected stale cache banner after lock failure: ${staleTxt.slice(0, 300)}`);
        });

        // 3. Tab 2 — Hardware (Cooling, hidden sub-tab zero-work, 4-fan keyboard+Atk.Value, power/fault truthfulness, Lighting)
        await test('Tab 2: Hardware', 'Safe 60–80°C Guard, 0 hidden-pane ticks, 4-fan keyboard+Atk.Value accessibility, power/fault truthfulness & Lighting spacing', async () => {
            ind.selectTab('hardware');
            await sleep(800);
            await shotActor('05-hardware-cooling', menu());
            const hwTxt = collectLabels(menu()).join(' ');
            assert(hwTxt.includes('Max Temp Guard'), `Hardware tab missing Max Temp Guard card`);
            assert(!hwTxt.includes('<=') && !hwTxt.includes('>='), `Hardware tab must use typographic ≤/≥, found ASCII in: ${hwTxt}`);

            // Verify unsafe sub-60°C presets are completely gone!
            for (const bad of ['35', '40', '45', '55'])
                assert(findButton(menu(), new RegExp(`^${bad}°C$`)) === null, `Unsafe ${bad}°C preset must NOT exist`);

            // AC-SPD-3 / AC-SPD-4: 10 identical snapshots must perform 0 hidden sub-tab updates & 0 collapsed fan-card syncs!
            const beforeCounts = ind._hardwareTab.getSubUpdateCounts();
            for (let i = 0; i < 10; i++)
                ind._hardwareTab.applySnapshot(ind._hwSnap, {streamActive: true, lastError: null});
            const afterCounts = ind._hardwareTab.getSubUpdateCounts();
            assert(afterCounts.power === beforeCounts.power && afterCounts.lights === beforeCounts.lights,
                `Hidden sub-tabs must NOT update during Cooling ticks: ${JSON.stringify(beforeCounts)} -> ${JSON.stringify(afterCounts)}`);
            assert(afterCounts.fanCardSyncs === beforeCounts.fanCardSyncs,
                `Collapsed Individual Fans drawer must NOT sync fan cards on ticks: ${beforeCounts.fanCardSyncs} -> ${afterCounts.fanCardSyncs}`);

            // Safe Max Temp Guard presets work cleanly (use real virtual pointer click on 60°C!)
            const cap60 = findButton(menu(), /^60°C$/);
            assert(cap60 !== null, '60°C Max Temp Guard button not found');
            await pointerClickActor(vPtr, cap60);
            await waitUntil(() => hwActions().some(l => l.includes('temp-cap') && l.includes('60')), 3000, 50);
            for (const c of ['65', '70', '80']) {
                const capBtn = findButton(menu(), new RegExp(`^${c}°C$`));
                assert(capBtn !== null, `${c}°C Max Temp Guard button not found`);
                clickBtn(capBtn);
                await waitUntil(() => hwActions().some(l => l.includes('temp-cap') && l.includes(c)), 3000, 50);
            }

            // R2-17 & R2-18: Expand Individual Fans drawer, capture top + bottom, navigate ALL 4 fans
            // via REAL KEY_Tab / Shift+Tab focus traversal, verify exact Atk.Value <-> RPM round-trip,
            // move away from max on Fan 4 (KEY_Left), and assert EXACT changed per-fan command!
            const fansDrawerBtn = findButton(menu(), /Individual Fans/);
            assert(fansDrawerBtn !== null, 'Individual Fans drawer not found');
            await pointerClickActor(vPtr, fansDrawerBtn);
            await sleep(450);
            await shotActor('06-hardware-fans-open', menu());
            const fanTxt = collectLabels(menu()).join(' ');
            assert(fanTxt.includes('3,400 RPM') && fanTxt.includes('5,400 RPM'),
                `Expected consistent comma RPM formatting inside fan cards: ${fanTxt.slice(0, 320)}`);

            // Place initial keyboard focus on the drawer header, then traverse purely via KEY_Tab / Shift+Tab!
            fansDrawerBtn.grab_key_focus();
            await sleep(80);

            const fanSpecs = [
                {idx: 1, name: 'CPU Fan 1', modeName: 'CPU Fan 1 mode Boost', cmdMode: 'boost', expMin: 0, expMax: 100, expStep: 5, expBefore: 50, expAfter: 55, beforeLbl: 'Target 50%', afterLbl: 'Target 55%'},
                {idx: 2, name: 'GPU Fan 2', modeName: 'GPU Fan 2 mode Boost', cmdMode: 'boost', expMin: 0, expMax: 100, expStep: 5, expBefore: 50, expAfter: 55, beforeLbl: 'Target 50%', afterLbl: 'Target 55%'},
                {idx: 3, name: 'CPU Fan 3', modeName: 'CPU Fan 3 mode RPM', cmdMode: 'rpm', expMin: 1200, expMax: 7600, expStep: 200, expBefore: 5400, expAfter: 5600, beforeLbl: 'Target 5,400 RPM', afterLbl: 'Target 5,600 RPM'},
                {idx: 4, name: 'GPU Fan 4', modeName: 'GPU Fan 4 mode Boost', cmdMode: 'boost', expMin: 0, expMax: 100, expStep: 5, expBefore: 100, expAfter: 95, beforeLbl: 'Target 100%', afterLbl: 'Target 95%'},
            ];
            for (const spec of fanSpecs) {
                const mBtn = await tabUntilFocused(
                    vKbd,
                    a => a instanceof St.Button && (a.accessible_name || '') === spec.modeName,
                    spec.modeName
                );
                if (!mBtn.checked) {
                    const modeActBefore = hwActions().length;
                    await pressKey(vKbd, Clutter.KEY_Return);
                    await waitUntil(() => hwActions().length > modeActBefore, 2500, 50);
                    await sleep(160);
                }

                // Traverse via real KEY_Tab straight into this fan's interactive slider!
                const slider = await tabUntilFocused(
                    vKbd,
                    a => a.accessible_role === Atk.Role.SLIDER
                        && (a.accessible_name || '').startsWith(`${spec.name} target slider`),
                    `${spec.name} target slider`
                );
                await sleep(140);

                const vis = isActorInScrollViewport(ind._scroll, slider, 4);
                assert(vis.ok, `R2-18: ${spec.name} slider clipped outside viewport (${JSON.stringify(vis)})`);

                // Verify exact native St.GenericAccessible / Atk.Value range, increment, and 1:1 agreement with displayed target!
                const acc = slider.get_accessible();
                assert(acc !== null, `${spec.name} accessible object missing`);
                assert(acc.get_minimum_value() === spec.expMin && acc.get_maximum_value() === spec.expMax,
                    `R2-18: ${spec.name} Atk.Value range expected ${spec.expMin}..${spec.expMax}, got ${acc.get_minimum_value()}..${acc.get_maximum_value()}`);
                assert(acc.get_minimum_increment() === spec.expStep,
                    `R2-18: ${spec.name} Atk.Value step expected ${spec.expStep}, got ${acc.get_minimum_increment()}`);
                const valBefore = acc.get_current_value();
                assert(valBefore === spec.expBefore,
                    `R2-18: ${spec.name} Atk.Value initial value expected ${spec.expBefore}, got ${valBefore}`);
                assert(collectLabels(menu()).includes(spec.beforeLbl),
                    `R2-18: ${spec.name} visible label expected '${spec.beforeLbl}'`);

                // Move AWAY from upper bound when at max (Fan 4 at 100% -> KEY_Left -> 95%)!
                const moveKey = valBefore >= spec.expMax ? Clutter.KEY_Left : Clutter.KEY_Right;
                const actBefore = hwActions().length;
                const expectedCmd = `fan|${spec.idx}|${spec.cmdMode}|${spec.expAfter}`;
                await pressKey(vKbd, moveKey);
                await waitUntil(() => hwActions().slice(actBefore).includes(expectedCmd), 3000, 50);
                const valAfter = acc.get_current_value();
                assert(valAfter !== valBefore && valAfter === spec.expAfter,
                    `R2-17/R2-18: ${spec.name} keyboard step must change value ${spec.expBefore} -> ${spec.expAfter}, got ${valAfter}`);
                assert(collectLabels(menu()).includes(spec.afterLbl),
                    `R2-18: ${spec.name} visible label after step expected '${spec.afterLbl}'`);

                // R2-18: Verify Atk.Value.set_current_value() exact round-trip on Fan 3 RPM (5400 -> exact 5400, then back to 5600)!
                if (spec.idx === 3) {
                    const doubleVal = n => {
                        const gv = new GObject.Value();
                        gv.init(GObject.TYPE_DOUBLE);
                        gv.set_double(n);
                        return gv;
                    };
                    const rtBefore = hwActions().length;
                    acc.set_current_value(doubleVal(5400));
                    await waitUntil(() => hwActions().slice(rtBefore).includes('fan|3|rpm|5400'), 2500, 50);
                    assert(acc.get_current_value() === 5400, `R2-18: Fan 3 set_current_value(5400) returned ${acc.get_current_value()}`);
                    const rtBack = hwActions().length;
                    acc.set_current_value(doubleVal(5600));
                    await waitUntil(() => hwActions().slice(rtBack).includes('fan|3|rpm|5600'), 2500, 50);
                    assert(acc.get_current_value() === 5600, `R2-18: Fan 3 set_current_value(5600) returned ${acc.get_current_value()}`);
                }

                // Traverse BACK via real Shift+Tab to per-fan Apply button & activate via KEY_Return!
                const applyBtn = await tabUntilFocused(
                    vKbd,
                    a => a instanceof St.Button && (a.accessible_name || '') === `Apply ${spec.name} target`,
                    `Apply ${spec.name} target`,
                    10,
                    true
                );
                await sleep(120);
                const visApply = isActorInScrollViewport(ind._scroll, applyBtn, 4);
                assert(visApply.ok, `R2-18: Apply ${spec.name} clipped outside viewport (${JSON.stringify(visApply)})`);

                const applyBefore = hwActions().length;
                await pressKey(vKbd, Clutter.KEY_Return);
                await waitUntil(() => hwActions().slice(applyBefore).includes(expectedCmd), 2500, 50);

                if (spec.idx === 4) {
                    await sleep(160);
                    await shotActor('06b-hardware-fans-bottom', menu());
                }
            }
            // Restore Fan 2 Auto / Fan 4 MAX and close drawer cleanly
            clickBtn(findButton(menu(), /^GPU Fan 2 mode Auto$/));
            clickBtn(findButton(menu(), /^GPU Fan 4 mode MAX$/));
            await sleep(200);
            clickBtn(fansDrawerBtn);
            await sleep(200);

            // Switch to Performance sub-tab: verify 'Custom' absent, R2-10 MMIO mismatch & warm-stale truthfulness & 2-step Max Power
            const perfBtn = findButton(menu(), /^Performance$/);
            assert(perfBtn !== null, 'Performance sub-tab not found');
            clickBtn(perfBtn);
            await sleep(400);
            await shotActor('07-hardware-performance', menu());
            const perfTxt = collectLabels(menu()).join(' ');
            assert(!perfTxt.includes('Custom'), `Broken 'Custom' profile must not appear`);

            // R2-10: Mismatched MSR 195W / MMIO 65W + backend uncapped=false MUST NOT claim 195W Active!
            const mmioSnap = JSON.parse(JSON.stringify(ind._hwSnap));
            mmioSnap.power.cpu_pl1_w = 195;
            mmioSnap.power.cpu_mmio_pl1_w = 65;
            mmioSnap.power.gpu_limit_w = 172;
            mmioSnap.power.gpu_max_w = 175;
            mmioSnap.power.cpu_uncapped = false;
            mmioSnap.power.gpu_uncapped = false;
            mmioSnap.power.uncapped = false;
            mmioSnap.power.gpu_limit_state = 'confirmed_limited';
            ind._hwClient.stopStream();
            ind._applyHwSnapshot(mmioSnap, false);
            await sleep(150);
            const mmioTxt = collectLabels(menu()).join(' ');
            assert(mmioTxt.includes('Stock Thermal Limits') && mmioTxt.includes('65W cap') && !mmioTxt.includes('195W CPU'),
                `R2-10: Mismatched MSR/MMIO must show Stock Thermal Limits + 65W cap, got: ${mmioTxt}`);

            // R2-10 & R4-06: Warm-cache-then-stall GPU & unverified_default inside BOTH main card AND expanded Advanced Power Tuning drawer!
            const advBtn = findButton(menu(), /Advanced Power Tuning/);
            assert(advBtn !== null, 'Advanced Power Tuning drawer button not found');
            clickBtn(advBtn);
            await sleep(250);

            for (const [st, expectedMain, expectedAdv] of [
                ['stale', '195W CPU Active · GPU stale', 'Stale'],
                ['unverified_default', '195W CPU Active · GPU unverified', 'Unverified'],
            ]) {
                const gpuEdgeSnap = JSON.parse(JSON.stringify(ind._hwSnap));
                gpuEdgeSnap.power.cpu_pl1_w = 195;
                gpuEdgeSnap.power.cpu_mmio_pl1_w = 195;
                gpuEdgeSnap.power.gpu_limit_w = 175;
                gpuEdgeSnap.power.gpu_max_w = 175;
                gpuEdgeSnap.power.gpu_limit_writable = true;
                gpuEdgeSnap.power.cpu_uncapped = true;
                gpuEdgeSnap.power.gpu_uncapped = true;
                gpuEdgeSnap.power.uncapped = true;
                gpuEdgeSnap.power.gpu_limit_state = st;
                ind._applyHwSnapshot(gpuEdgeSnap, false);
                await sleep(160);
                const edgeTxt = collectLabels(menu()).join(' ');
                assert(edgeTxt.includes(expectedMain) && !edgeTxt.includes('175W GPU Active'),
                    `R2-10/R4-06 (${st}): main status expected '${expectedMain}', got: ${edgeTxt.slice(0, 320)}`);
                assert(edgeTxt.includes(`GPU Power Limit ${expectedAdv}`),
                    `R4-06 (${st}): Advanced drawer GPU row expected '${expectedAdv}', got: ${edgeTxt}`);
                for (const w of ['80W', '115W', '150W', '175W']) {
                    const gBtn = findButton(menu(), new RegExp(`^GPU Power Limit ${w}$`), true);
                    assert(gBtn !== null, `R4-06: GPU Power Limit ${w} button missing`);
                    assert(gBtn.checked === false && gBtn.reactive === false && gBtn.can_focus === false
                        && gBtn.has_style_pseudo_class('insensitive') === true,
                        `R4-06 (${st}): GPU preset ${w} must be unchecked, disabled & :insensitive`);
                }
            }
            clickBtn(advBtn);
            await sleep(180);
            ind._hwClient.startStream();
            await sleep(200);

            const beforeUncap = hwActions().filter(l => l.startsWith('uncap')).length;
            const maxPwrBtn = findButton(menu(), /^Max Power$/);
            assert(maxPwrBtn !== null, 'Max Power button not found');
            clickBtn(maxPwrBtn);
            await sleep(300);
            assert(hwActions().filter(l => l.startsWith('uncap')).length === beforeUncap, '1st click on Max Power must NOT uncap immediately');
            const confirmUncap = findButton(menu(), /^Confirm Max Power$/);
            assert(confirmUncap !== null, 'Confirm Max Power button not shown');
            clickBtn(confirmUncap);
            await sleep(400);
            assert(hwActions().filter(l => l.startsWith('uncap')).length === beforeUncap + 1, '2nd click must execute uncap');

            // Switch to Lighting sub-tab: AC-UI-1 assert #00D4FF to On gap >= 6px & uniform equal swatch widths!
            const lightBtn = findButton(menu(), /^Lighting$/);
            assert(lightBtn !== null, 'Lighting sub-tab not found');
            clickBtn(lightBtn);
            await sleep(400);
            await shotActor('08-hardware-lighting', menu());
            const {colorCurLbl, powerLightBtn} = ind._hardwareTab.getLightingActors();
            const [cx] = colorCurLbl.get_transformed_position();
            const [cw] = colorCurLbl.get_transformed_size();
            const [px] = powerLightBtn.get_transformed_position();
            const gapPx = px - (cx + cw);
            assert(gapPx >= 6, `AC-UI-1: #00D4FF collides with On button (gap=${gapPx.toFixed(1)}px, expected >= 6px)`);
            const swatches = findButtonsByClass(menu(), 'ac-hw-swatch');
            assert(swatches.length === 8, `Expected 8 lighting swatches, got ${swatches.length}`);
            const swatchWidths = swatches.map(s => Math.round(s.get_transformed_size()[0]));
            const widthSpread = Math.max(...swatchWidths) - Math.min(...swatchWidths);
            assert(widthSpread <= 2, `Expected uniform equal-width color swatches, got widths: ${JSON.stringify(swatchWidths)}`);

            const cyanBtn = findButton(menu(), /Cyan/);
            assert(cyanBtn !== null, 'Cyan lighting swatch not found');
            clickBtn(cyanBtn);
            await sleep(300);

            // R2-10 & AC-UI-2: Recovery Restricted (boot_defaults) surfaces BEFORE generic read-only + sets badge=bad + :insensitive!
            const bdSnap = JSON.parse(JSON.stringify(ind._hwSnap));
            bdSnap.read_only = true;
            bdSnap.daemon_connected = false;
            bdSnap.faults = {boot_defaults: 'Boot defaults missing; destructive overrides blocked'};
            ind._hwClient.stopStream();
            ind._applyHwSnapshot(bdSnap, false);
            await sleep(150);
            assert(powerLightBtn.reactive === false && powerLightBtn.can_focus === false
                && powerLightBtn.has_style_pseudo_class('insensitive') === true,
                'Read-only disabled button must have reactive=false, can_focus=false, and :insensitive pseudo-class');
            assert(ind._cachedHwBadge === 'bad', `boot_defaults fault must set hardware badge to bad, got: ${ind._cachedHwBadge}`);
            const bdLabels = collectLabels(menu());
            assert(bdLabels.some(l => l.includes('Recovery Restricted')),
                `R2-10: boot_defaults fault must surface Recovery Restricted before Read-Only notice: ${bdLabels.join(' | ').slice(0, 300)}`);
            ind._hwClient.startStream();
        });

        // 4. Tab 3 — Optimize (zero mid-number truncation, zero-byte cleanup truthfulness, Safe/Deep/Aggressive confirmations)
        await test('Tab 3: Optimize', 'Zero mid-number ellipsis, zero-byte cleanup truthfulness, Safe/Deep/Aggressive confirmations scrolled into viewport', async () => {
            // R2-12: Zero-byte AVAILABLE anonymous volume -> Cleanup available · size unknown (never Already clean / Clean!)
            setScenario('zero-byte-cleanup', 0.1);
            ind.selectTab('optimize');
            ind.refreshAll(true);
            await waitUntil(() => !ind._updLoading && ind._updSnap?.results?.some(r => r.id === 'clean-podman' && r.status === 'AVAILABLE' && r.estimated_reclaim_bytes === 0), 8000);
            await sleep(250);
            const zTxt = collectLabels(menu()).join(' ');
            assert(zTxt.includes('Cleanup available · size unknown') && zTxt.includes('Available') && !zTxt.includes('Already clean'),
                `R2-12: Zero-byte AVAILABLE cleanup must show Cleanup available · size unknown, got: ${zTxt.slice(0, 340)}`);

            // Switch to rich updates-dirty scenario for visual overview & full confirmation checks
            setScenario('updates-dirty', 0.1);
            ind.refreshAll(true);
            await waitUntil(() => !ind._updLoading && ind._updSnap?.results?.some(r => r.id === 'clean-deep' && r.estimated_reclaim_bytes > 0), 8000);
            await ind.runHwCmd(['status']);
            await sleep(450);
            await shotActor('09-optimize-overview', menu());

            const optLabels = collectLabels(menu());
            const optTxt = optLabels.join(' ');
            assert(optTxt.includes('NVMe Storage') && optTxt.includes('Low-Latency Mode') && optTxt.includes('Storage Cleanup'),
                `Optimize tab missing expected cards`);
            assert(!optTxt.includes('<=') && !optTxt.includes('>='), 'Optimize tab must use typographic ≤/≥');

            // AC-UI-6 / AC-UI-5: Verify zero mid-number truncation & non-ellipsized cleanup subtitles
            const detailActors = collectLabelActors(ind._optimizeTab.actor, 'ac-row-detail');
            for (const lblActor of detailActors) {
                const t = lblActor.text || '';
                assert(!/\d\.\d\s*…$/.test(t) && !/:\s*\d+\s*…$/.test(t), `Mid-number truncation in subtitle: ${t}`);
                const layout = lblActor.clutter_text?.get_layout?.();
                if (layout && typeof layout.is_ellipsized === 'function')
                    assert(!layout.is_ellipsized(), `Cleanup subtitle ellipsized in Pango layout: "${t}"`);
            }

            // Enable Speed Tuning + Quick Boost
            const optBtn = findButton(menu(), /Enable Speed Tuning|Restore Defaults/);
            assert(optBtn !== null, 'Speed Tuning toggle button not found');
            clickBtn(optBtn);
            await sleep(450);
            assert(hwActions().some(l => l.includes('optimize') && l.includes('apply')), 'Expected optimize apply');

            const boostBtn = findButton(menu(), /^Quick Boost$/);
            assert(boostBtn !== null, 'Quick Boost button not found');
            clickBtn(boostBtn);
            await sleep(450);
            assert(hwActions().some(l => l.includes('optimize') && l.includes('boost')), 'Expected optimize boost');
            const boostFeedback = collectLabelActors(ind._optimizeTab.actor, 'ac-opt-feedback').map(a => a.text || '').join(' ');
            const boostCardTxt = collectLabels(boostBtn.get_parent().get_parent()).join(' ');
            const boostA11y = boostBtn.accessible_name || '';
            assert(boostFeedback.includes('Quick Boost') && !/journal|vacuum/i.test(boostFeedback)
                && !/journal|vacuum/i.test(boostCardTxt) && !/journal|vacuum/i.test(boostA11y),
                `R12-07: Quick Boost card/feedback must stay non-destructive without journal vacuum claims: feedback="${boostFeedback}" card="${boostCardTxt}" a11y="${boostA11y}"`);

            // R2-11 & R4-07: Exercise ALL THREE confirmations (Safe Clean, Aggressive Clean, Deep Clean) + capture all 3 PNGs!
            // 1) Safe Clean: discloses Trash, anonymous volumes & aged core dumps (>=7d); Cancel -> 0, Confirm -> 1
            const beforeSafe = termActions().length;
            const safeBtn = findButton(menu(), /^Safe Clean$/);
            assert(safeBtn !== null, 'Safe Clean button not found');
            clickBtn(safeBtn);
            await sleep(280);
            assert(termActions().length === beforeSafe, '1st click on Safe Clean must NOT launch terminal');
            const confirmSafe = findButton(menu(), /^Confirm Safe Clean$/);
            assert(confirmSafe !== null, 'Confirm Safe Clean inline button not found');
            const safeTxt = collectLabels(menu()).join(' ');
            assert(safeTxt.includes('1.79 GiB') && safeTxt.includes('Trash') && safeTxt.includes('anonymous volumes') && /core\s*dump/i.test(safeTxt)
                && safeTxt.includes('/var/tmp') && /Flatpak/i.test(safeTxt) && /Stopped\/created/i.test(safeTxt)
                && safeTxt.includes('TRIM'),
                `R2-11/R10-06/R12-09/R14-12: Safe Clean confirm must show tier-specific 1.79 GiB & disclose Trash, /var/tmp scratch, Flatpaks, TRIM, stopped/created containers, anonymous volumes & aged core dumps: ${safeTxt}`);
            const safeVis = isActorInScrollViewport(ind._scroll, confirmSafe, 4);
            assert(safeVis.ok, `R4-07: Confirm Safe Clean clipped outside viewport (${JSON.stringify(safeVis)})`);
            await shotActor('10a-optimize-confirm-safe', menu());
            const cancelSafe = findButton(menu(), /^Cancel$/);
            assert(cancelSafe !== null, 'Safe Clean Cancel button not found');
            clickBtn(cancelSafe);
            await sleep(180);
            assert(termActions().length === beforeSafe, 'Safe Clean Cancel must launch 0 commands');
            clickBtn(safeBtn);
            await sleep(220);
            clickBtn(findButton(menu(), /^Confirm Safe Clean$/));
            await sleep(300);
            const afterSafe = termActions();
            assert(afterSafe.length === beforeSafe + 1 && afterSafe[afterSafe.length - 1].includes('--cleanup-only|--cleanup|safe'),
                `Unexpected Safe Clean argv: ${afterSafe.join(' ; ')}`);
            open();
            ind.selectTab('optimize');
            await sleep(300);

            // 2) Aggressive Clean: unambiguous drawer hint + full cumulative disclosure; Cancel -> 0, Confirm -> 1
            const beforeAggr = termActions().length;
            const aggrBtn = findButton(menu(), /Aggressive Clean/);
            assert(aggrBtn !== null, 'Aggressive Clean drawer not found');
            const optOverviewTxt = collectLabels(menu()).join(' ');
            assert(optOverviewTxt.includes('Images · Downloads · Kernels') && !optOverviewTxt.includes('Images · >30d'),
                `R11-09: Aggressive drawer hint must say 'Images · Downloads · Kernels', never 'Images · >30d': ${optOverviewTxt}`);
            clickBtn(aggrBtn);
            await sleep(280);
            const aggrTxt = collectLabels(menu()).join(' ');
            assert(aggrTxt.includes('At least ~29.4 GiB')
                && aggrTxt.includes('(+ unscanned: Downloads installers (>30d), Superseded kernels (keeps 2 newest incl. active + rescue), Migration scratch)')
                && !aggrTxt.includes('unscanned: Downloads >30d, old kernels, all unused Podman images')
                && aggrTxt.includes('All unused Podman images (any age)') && aggrTxt.includes('Downloads installers (>30d)')
                && aggrTxt.includes('keeps 2 newest incl. active + rescue')
                && aggrTxt.includes('merged Git worktrees') && aggrTxt.includes('anonymous volumes')
                && aggrTxt.includes('TRIM') && aggrTxt.includes('Btrfs balance')
                && !/Podman images[^;]*>30d/i.test(aggrTxt),
                `R2-11/R10-06/R11-06/R12-09/R14-12/R15-13: Aggressive Clean must show tier-specific lower bound (29.4 GiB incl. scanned Podman images), exact production unscanned categories, and full cumulative destructive scope: ${aggrTxt}`);
            const confirmAggrFirst = findButton(menu(), /^Confirm Aggressive Clean$/);
            assert(confirmAggrFirst !== null, 'Confirm Aggressive Clean button not found');
            const aggrVis = isActorInScrollViewport(ind._scroll, confirmAggrFirst, 4);
            assert(aggrVis.ok, `R4-07/R15-13: Confirm Aggressive Clean clipped outside viewport (${JSON.stringify(aggrVis)})`);
            await shotActor('10b-optimize-confirm-aggressive', menu());

            // R15-14: Strict single active confirmation tier (reverse-order switching: Aggressive -> Safe -> Aggressive -> Deep)
            clickBtn(findButton(menu(), /^Safe Clean$/));
            await sleep(200);
            assert(findButton(menu(), /^Confirm Safe Clean$/) !== null && findButton(menu(), /^Confirm Aggressive Clean$/) === null,
                'R15-14: Opening Safe Clean must immediately close Aggressive Clean drawer');
            clickBtn(aggrBtn);
            await sleep(200);
            assert(findButton(menu(), /^Confirm Aggressive Clean$/) !== null && findButton(menu(), /^Confirm Safe Clean$/) === null,
                'R15-14: Opening Aggressive Clean must immediately hide Safe Clean confirmation');
            clickBtn(findButton(menu(), /^Deep Clean$/));
            await sleep(200);
            assert(findButton(menu(), /^Confirm Deep Clean$/) !== null && findButton(menu(), /^Confirm Aggressive Clean$/) === null,
                'R15-14: Opening Deep Clean must immediately close Aggressive Clean drawer');
            clickBtn(findButton(menu(), /^Cancel$/));
            await sleep(160);
            clickBtn(aggrBtn);
            await sleep(220);

            const cancelAggr = findButton(menu(), /^Cancel Aggressive Clean$/);
            assert(cancelAggr !== null, 'Cancel Aggressive Clean button not found');
            clickBtn(cancelAggr);
            await sleep(180);
            assert(termActions().length === beforeAggr, 'Aggressive Clean Cancel must launch 0 commands');
            clickBtn(aggrBtn);
            await sleep(220);
            const confirmAggr = findButton(menu(), /^Confirm Aggressive Clean$/);
            assert(confirmAggr !== null, 'Confirm Aggressive Clean button not found');
            clickBtn(confirmAggr);
            await sleep(300);
            const afterAggr = termActions();
            assert(afterAggr.length === beforeAggr + 1
                && afterAggr[afterAggr.length - 1].includes('--cleanup-only|--cleanup|aggressive|--confirm-aggressive'),
                `Unexpected Aggressive Clean argv: ${afterAggr.join(' ; ')}`);
            open();
            ind.selectTab('optimize');
            await sleep(300);

            // R4-07: Failed clean-podman scan + legacy cached Deep plan omitting core dumps must render incomplete total + core dumps!
            const failedPlanSnap = JSON.parse(JSON.stringify(ind._updSnap));
            const podTask = failedPlanSnap.results.find(r => r.id === 'clean-podman');
            podTask.status = 'FAILED';
            podTask.estimated_reclaim_bytes = 0;
            podTask.error = 'podman metadata failure';
            failedPlanSnap.cleanup_tier_plan.deep.estimate_complete = true;
            failedPlanSnap.cleanup_tier_plan.deep.scope_items = ['Trash & caches', 'Podman images', 'Dev builds'];
            ind._optimizeTab.updateUpdaterSnapshot(failedPlanSnap, false, null);
            const deepBtnPre = findButton(menu(), /^Deep Clean$/);
            clickBtn(deepBtnPre);
            await sleep(220);
            const failConfirmTxt = collectLabels(menu()).join(' ');
            assert(failConfirmTxt.includes('At least ~') && failConfirmTxt.includes('scan failed')
                && /core\s*dump.*≥7d/i.test(failConfirmTxt),
                `R4-07: Failed scan + legacy plan must show At least ~, scan failed & core dumps >=7d: ${failConfirmTxt}`);
            clickBtn(findButton(menu(), /^Cancel$/));
            await sleep(160);
            ind._optimizeTab.updateUpdaterSnapshot(ind._updSnap, false, null);
            await sleep(160);

            // 3) Deep Clean: discloses full 25.8 GiB + Trash/Podman/core dumps + viewport visibility; Confirm -> 1
            const beforeCount = termActions().length;
            const deepBtn = findButton(menu(), /^Deep Clean$/);
            assert(deepBtn !== null, 'Deep Clean button not found');
            clickBtn(deepBtn);
            await sleep(300);
            assert(termActions().length === beforeCount, '1st click on Deep Clean must NOT launch terminal');
            const confirmDeep = findButton(menu(), /^Confirm Deep Clean$/);
            assert(confirmDeep !== null, 'Confirm Deep Clean inline button not found');

            const confirmTxt = collectLabels(menu()).join(' ');
            assert(confirmTxt.includes('25.8 GiB') && confirmTxt.includes('Trash') && confirmTxt.includes('Podman') && /core\s*dump/i.test(confirmTxt),
                `AC-UI-1/R2-11: Deep Clean confirmation must disclose full 25.8 GiB + Trash/Podman/core dumps scope, got: ${confirmTxt}`);

            // Verify Confirm Deep Clean button is 100% inside visible ScrollView viewport after scrollIntoView!
            const deepVis = isActorInScrollViewport(ind._scroll, confirmDeep, 2);
            assert(deepVis.ok, `AC-UI-5: Confirm Deep Clean clipped outside viewport (${JSON.stringify(deepVis)})`);

            await shotActor('10-optimize-confirm-deep', menu());
            clickBtn(confirmDeep);
            await sleep(400);
            const after = termActions();
            assert(after.length === beforeCount + 1 && after[after.length - 1].includes('--cleanup-only|--cleanup|deep'),
                `Unexpected Deep Clean argv: ${after.join(' ; ')}`);
        });

        // 5. D-Bus Open & OpenTab, Real Compiled ai-controld --dry-run IPC & Single-Graph Hot-Reload ?v=2
        await test('D-Bus, Real Daemon Socket & Hot-Reload', 'OpenTab confirms Unleash, real compiled ai-controld --dry-run IPC, and ?v=2 loads fresh single graph', async () => {
            close();
            await sleep(400);
            assert(ind._hwProc === null && ind._hwConn === null && ind._hwStreamActive === false,
                'HW stream must stop immediately on menu close');

            // D-Bus OpenTab('hardware', 'power-confirm') opens Performance confirmation WITHOUT immediate uncap!
            const uncapBefore = hwActions().filter(l => l.startsWith('uncap')).length;
            await new Promise((resolve, reject) => {
                Gio.DBus.session.call(
                    'org.gnome.Shell',
                    '/io/github/danielmapar/AiControl',
                    'io.github.danielmapar.AiControl',
                    'OpenTab',
                    new GLib.Variant('(ss)', ['hardware', 'power-confirm']),
                    null,
                    Gio.DBusCallFlags.NONE,
                    5000,
                    null,
                    (conn, res) => {
                        try { conn.call_finish(res); resolve(); } catch (e) { reject(e); }
                    }
                );
            });
            await sleep(400);
            assert(ind.menu.isOpen === true && ind.getActiveTab() === 'hardware', 'D-Bus OpenTab did not open Hardware tab');
            assert(findButton(menu(), /^Confirm Max Power$/) !== null, 'OpenTab(hardware, power-confirm) must show Confirm Max Power');
            assert(hwActions().filter(l => l.startsWith('uncap')).length === uncapBefore, 'OpenTab must NOT uncap before confirmation');

            // R2-17: Real compiled Rust ai-controld --dry-run IPC inside sandbox!
            assert(REAL_DAEMON && GLib.file_test(REAL_DAEMON, GLib.FileTest.IS_EXECUTABLE),
                `Compiled Rust ai-controld binary not found at AC_REAL_DAEMON=${REAL_DAEMON}`);
            const realSock = `${SC}/real-controld.sock`;
            const realCfg = `${SC}/real-controld.json`;
            try { GLib.unlink(realSock); } catch {}
            const daemonProc = Gio.Subprocess.new(
                [REAL_DAEMON, '--socket', realSock, '--config', realCfg, '--group', '', '--dry-run'],
                Gio.SubprocessFlags.STDOUT_SILENCE | Gio.SubprocessFlags.STDERR_SILENCE
            );
            try {
                await waitUntil(() => GLib.file_test(realSock, GLib.FileTest.EXISTS), 6000, 50);
                GLib.setenv('AC_LIVE', '1', true);
                GLib.setenv('AI_CONTROL_SOCK', realSock, true);
                ind._hwClient.stopStream();
                ind._hwClient.startStream();
                await waitUntil(() => ind._hwViaSocket === true && ind._hwSnap?.version === '1.3.0', 6000, 50);
                assert(ind._hwViaSocket === true, 'HardwareClient must stream directly from real ai-controld socket');
                const statusReply = await ind.runHwCmd(['status']);
                assert(statusReply?.ok === true && statusReply?.version === '1.3.0' && statusReply?.daemon_connected === true,
                    `Unexpected real ai-controld status reply: ${JSON.stringify(statusReply).slice(0, 220)}`);
                const boostReply = await ind.runHwCmd(['fan', '1', 'boost', '60']);
                assert(boostReply?.ok === true, `Unexpected real ai-controld dry-run fan reply: ${JSON.stringify(boostReply).slice(0, 220)}`);
            } finally {
                GLib.setenv('AC_LIVE', '0', true);
                GLib.unsetenv('AI_CONTROL_SOCK');
                ind._hwClient.stopStream();
                try { daemonProc.send_signal(15); } catch {}
                try {
                    await new Promise(resolve => daemonProc.wait_async(null, () => resolve()));
                } catch {}
                try { GLib.unlink(realSock); } catch {}
                try { GLib.unlink(realCfg); } catch {}
            }

            // Destroy-in-flight + ?v=2 hot-reload single-module-graph check
            const uid1 = ind._widgetsUid;
            setScenario('stream', 0.4);
            ind.refreshAll(true);
            await sleep(150);
            ind.destroy();
            assert(ind._hwClient.pendingTimerCount === 0 && ind._hwClient.pendingCancellableCount === 0,
                'HardwareClient leaked timers/cancellables on destroy');
            assert(ind._updStream.pendingTimerCount === 0 && ind._updStream.pendingCancellableCount === 0,
                'UpdaterStream leaked timers/cancellables on destroy');
            await sleep(300);

            const ind2 = await this._load('2');
            await sleep(400);
            assert(ind2._widgetsUid !== uid1,
                `Hot-reload ?v=2 must load a fresh single widgets module graph (${uid1} vs ${ind2._widgetsUid})`);
            ind2.menu.open(false);
            await sleep(400);
            assert(ind2.menu.isOpen === true, 'Hot-reloaded ?v=2 indicator failed to open');
            ind2.destroy();
            await sleep(250);
        });

        write(`${OUT}/e2e-results.json`, JSON.stringify(results, null, 2));
        write(`${OUT}/DONE`, results.some(r => r.status === 'FAIL') ? 'checks failed' : 'ok');
    }
}
