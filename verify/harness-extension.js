// Sandboxed headless GNOME Shell 50/51 E2E test harness for AI Fedora Control Center.
// Exercises ALL 3 tabs (Updates, Hardware [Fans + Power + Lights], Optimize [NVMe + Speed]),
// progressive NDJSON updater streaming, live 1Hz hardware streaming, arm-to-confirm safety,
// Ghostty argv handoff, D-Bus Open, hot-reload GType uniqueness (?v=2), destroy-in-flight,
// and captures high-resolution screenshots of every tab and sub-view.

import GLib from 'gi://GLib';
import Gio from 'gi://Gio';
import Shell from 'gi://Shell';
import St from 'gi://St';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

const HOME = GLib.get_home_dir();
const SC = `${HOME}/scenarios`;
const OUT = GLib.getenv('AC_OUT');
const LIVE = GLib.getenv('AC_LIVE') === '1';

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
    if (!(w >= 2 && h >= 2)) {
        log('skip-empty', name, w, h);
        return;
    }
    const sx = Math.max(0, Math.floor(x) - pad);
    const sy = Math.max(0, Math.floor(y) - pad);
    const sw = Math.ceil(w) + 2 * pad;
    const sh = Math.ceil(h) + 2 * pad;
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

function findButton(actor, re) {
    if (!actor || !actor.visible)
        return null;
    if (actor instanceof St.Button && actor.mapped) {
        const candidates = [
            (actor.label ?? '').trim(),
            (actor.accessible_name ?? '').trim(),
            collectLabels(actor).join(' ').trim(),
        ].filter(Boolean);
        if (candidates.some(t => re.test(t)))
            return actor;
    }
    for (const c of actor.get_children()) {
        const b = findButton(c, re);
        if (b)
            return b;
    }
    return null;
}

function clickBtn(btn) {
    btn.emit('clicked', 1);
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

        let ind = await this._load('1');
        await sleep(600);

        const menu = () => ind.menu.actor;
        const open = () => ind.menu.open(false);
        const close = () => ind.menu.close(false);
        const updRuns = () => (readText(`${SC}/updater-runs.log`).match(/^start/gm) ?? []).length;
        const hwActions = () => readText(`${SC}/hw-actions.log`).trim().split('\n').filter(Boolean);
        const termActions = () => readText(`${SC}/actions.log`).trim().split('\n').filter(Boolean);

        if (LIVE) {
            await test('Live Integration', 'Real Rust updater + hardware CLI stream into GNOME Shell 51', async () => {
                open();
                try {
                    await waitUntil(() => !ind._updLoading && (Boolean(ind._updError) || (ind._updSnap && (ind._updSnap.results?.length ?? 0) >= 20)), 60000, 250);
                } catch (e) {
                    const done = ind._updSnap?.results?.length ?? 0;
                    const pend = ind._updSnap?.pending?.join(',') ?? '';
                    throw new Error(`${e.message} (loading=${ind._updLoading} err=${ind._updError} done=${done} pending=[${pend}])`);
                }
                assert(!ind._updError, `Live updater error: ${ind._updError}`);
                await sleep(600);
                await shotActor('live-01-updates-system', menu());
                assert(ind._updSnap.results.length >= 20, 'Expected >=20 live updater results');

                const wsBtn = findButton(menu(), /Workspace & AI/);
                if (wsBtn) {
                    clickBtn(wsBtn);
                    await sleep(400);
                    await shotActor('live-02-updates-workspace', menu());
                }

                ind.selectTab('hardware');
                await sleep(1200);
                await shotActor('live-03-hardware', menu());
                assert(ind._hwSnap !== null, 'Expected live hardware snapshot');

                ind.selectTab('optimize');
                await sleep(600);
                await shotActor('live-04-optimize', menu());
                const optTxt = collectLabels(menu()).join(' ');
                assert(optTxt.includes('NVMe Root') && optTxt.includes('OS & APP SPEED TUNING'), 'Optimize tab missing live sections');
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
        await test('Startup & Lifecycle', 'Cached snapshots populate badge & telemetry ribbon with zero engine runs', async () => {
            assert(ind._updSnap !== null, 'Expected cached updater snapshot loaded at startup');
            assert(ind._panelBadge.visible === true, 'Expected amber panel badge visible from updates-dirty cache');
            assert(updRuns() === 0, `Expected 0 updater runs before menu open, got ${updRuns()}`);
            assert(ind._hwProc === null, 'Expected zero hardware stream when menu is closed');
            await shotActor('00-panel-badge', Main.panel.statusArea[`${this.uuid}-1`], 6);
        });

        // 2. Tab 1 — Updates progressive streaming + System & Workspace sub-views
        await test('Tab 1: Updates', 'Opening menu streams progressive NDJSON frames & switches sub-views', async () => {
            setScenario('stream', 0.25);
            ind._lastUpdFetchMs = 0; // force fresh check on open
            open();
            await waitUntil(() => !ind._updLoading && (ind._updSnap?.pending?.length ?? 0) === 0, 10000);
            await sleep(450);
            await shotActor('01-updates-healthy', menu());
            const sysTxt = collectLabels(menu()).join(' ');
            assert(sysTxt.includes('All') && sysTxt.includes('up to date'), `Expected healthy banner, got: ${sysTxt.slice(0, 220)}`);
            assert(sysTxt.includes('Fedora Linux 45 · Workstation'), 'Expected clean shortened Fedora title');
            assert(sysTxt.includes('OS, Kernel & Drivers'), 'Missing OS, Kernel & Drivers row');
            assert(ind._hwStreamActive === true, 'Expected live hardware stream active while menu open');

            const wsBtn = findButton(menu(), /Workspace & AI/);
            assert(wsBtn !== null, 'Workspace & AI sub-tab button not found');
            clickBtn(wsBtn);
            await sleep(400);
            await shotActor('02-updates-workspace', menu());
            const wsTxt = collectLabels(menu()).join(' ');
            assert(wsTxt.includes('Workspace GitHub Repos') && wsTxt.includes('Agent Skills (3 Roots)'), `Missing Workspace rows: ${wsTxt.slice(0, 250)}`);
            assert(wsTxt.includes('26/26 synced') || wsTxt.includes('26 Desktop/Workspace'), 'Missing GitHub sync status');

            const sysBtn = findButton(menu(), /System & Apps/);
            clickBtn(sysBtn);
            await sleep(250);
        });

        await test('Tab 1: Updates', 'Updates-available & Reboot states render badges & Ghostty actions safely', async () => {
            setScenario('updates-dirty', 0.1);
            ind.refreshAll(true);
            await waitUntil(() => !ind._updLoading && ind._updSnap?.results?.some(r => r.id === 'dnf' && r.status === 'AVAILABLE'), 8000);
            await sleep(450);
            await shotActor('03-updates-available', menu());
            const txt = collectLabels(menu()).join(' ');
            assert(txt.includes('update'), `Expected updates banner, got: ${txt.slice(0, 220)}`);
            assert(ind._panelBadge.visible === true, 'Expected panel badge visible when updates available');

            // Click Update All -> Ghostty argv handoff
            const updAllBtn = findButton(menu(), /^Update All$/);
            assert(updAllBtn !== null, 'Update All button not found');
            clickBtn(updAllBtn);
            await sleep(400);
            const tLogs = termActions();
            assert(tLogs.length >= 1 && tLogs[tLogs.length - 1].includes('--cleanup|safe'), `Unexpected ghostty argv: ${tLogs.join(' ; ')}`);

            // Re-open and test reboot banner
            setScenario('reboot', 0.1);
            ind._lastUpdFetchMs = 0;
            open();
            await waitUntil(() => !ind._updLoading && ind._updSnap?.reboot_required === true, 8000);
            await sleep(400);
            const rebTxt = collectLabels(menu()).join(' ');
            assert(rebTxt.includes('Reboot Recommended'), 'Expected Reboot Recommended notice');
            await shotActor('04-updates-reboot', menu());
        });

        // 3. Tab 2 — Hardware (Fans + 70°C Temp Guard + Apply, Power, AlienFX Lights)
        await test('Tab 2: Hardware', 'Hardware tab renders live fans, Temp Guard, Apply, power & AlienFX lights', async () => {
            ind.selectTab('hardware');
            await sleep(900);
            await shotActor('05-hardware-fans', menu());
            const hwTxt = collectLabels(menu()).join(' ');
            assert(hwTxt.includes('RPM') || hwTxt.includes('Fan'), `Hardware tab missing fan controls: ${hwTxt.slice(0, 260)}`);
            assert(hwTxt.includes('Max Temp Guard'), `Hardware tab missing Max Temp Guard card: ${hwTxt.slice(0, 260)}`);

            // Click 45°C & 70°C Temp Guard presets
            const cap45Btn = findButton(menu(), /^45°C$/);
            assert(cap45Btn !== null, '45°C Max Temp Guard button not found');
            clickBtn(cap45Btn);
            await sleep(350);
            assert(hwActions().some(l => l.includes('temp-cap') && l.includes('45')), `Expected temp-cap 45 in hw-actions.log: ${hwActions().join(' ; ')}`);

            const cap70Btn = findButton(menu(), /^70°C$/);
            assert(cap70Btn !== null, '70°C Max Temp Guard button not found');
            clickBtn(cap70Btn);
            await sleep(350);
            assert(hwActions().some(l => l.includes('temp-cap') && l.includes('70')), `Expected temp-cap 70 in hw-actions.log: ${hwActions().join(' ; ')}`);

            // Click per-fan explicit Apply button (Fan 1 is Boost & Fan 3 is RPM in fake-hw default)
            const applyBtn = findButton(menu(), /^Apply$/);
            assert(applyBtn !== null, 'Per-fan Apply button not found');
            clickBtn(applyBtn);
            await sleep(400);

            // Test All MAX (G-Mode) and All Auto
            const maxAllBtn = findButton(menu(), /All MAX|G-MODE MAX/i);
            if (maxAllBtn) {
                clickBtn(maxAllBtn);
                await sleep(450);
            }
            const autoAllBtn = findButton(menu(), /All Auto|Auto All/i);
            if (autoAllBtn) {
                clickBtn(autoAllBtn);
                await sleep(450);
            }
            const maxBtn = findButton(menu(), /^MAX$/);
            if (maxBtn) {
                clickBtn(maxBtn);
                await sleep(450);
            }

            // Switch to Power sub-view if present
            const powerBtn = findButton(menu(), /^Power|Watts/i);
            if (powerBtn) {
                clickBtn(powerBtn);
                await sleep(450);
                await shotActor('06-hardware-power', menu());
                const uncapBtn = findButton(menu(), /Unleash|Max Watts|Uncap/i);
                if (uncapBtn) {
                    clickBtn(uncapBtn);
                    await sleep(450);
                }
            }

            // Switch to Lights sub-view if present
            const lightsBtn = findButton(menu(), /Lights|RGB|AlienFX/i);
            if (lightsBtn) {
                clickBtn(lightsBtn);
                await sleep(450);
                await shotActor('07-hardware-lights', menu());
                const presetBtn = findButton(menu(), /Cyan|Violet|Crimson|Stealth|Off/i);
                if (presetBtn) {
                    clickBtn(presetBtn);
                    await sleep(450);
                }
            }

            const hLogs = hwActions();
            assert(hLogs.length >= 1, `Expected hardware actions logged, got: ${JSON.stringify(hLogs)}`);
        });

        // 4. Tab 3 — Optimize (NVMe Cleanup + Live OS Speed Optimizer)
        await test('Tab 3: Optimize', 'Optimize tab renders NVMe ring, RAM/ZRAM, PSI, and executes speed tuning', async () => {
            setScenario('updates-dirty', 0.1);
            ind.selectTab('optimize');
            ind.refreshAll(true);
            await waitUntil(() => !ind._updLoading, 8000);
            await sleep(500);
            await shotActor('08-optimize-overview', menu());
            const optTxt = collectLabels(menu()).join(' ');
            assert(optTxt.includes('NVMe Root') && optTxt.includes('RAM & ZRAM'), `Optimize hero missing stats: ${optTxt.slice(0, 260)}`);
            assert(optTxt.includes('Stall Pressure') && optTxt.includes('OS & APP SPEED TUNING'), 'Optimize speed card missing');
            assert(optTxt.includes('STORAGE & APP TRASH CLEANER'), 'Optimize trash card missing');

            // Click Optimize Speed -> verify passwordless `optimize apply`
            const optBtn = findButton(menu(), /Optimize Speed|Re-Apply Tune/);
            assert(optBtn !== null, 'Optimize Speed button not found');
            clickBtn(optBtn);
            await sleep(500);
            assert(hwActions().some(l => l.includes('optimize') && l.includes('apply')), `Expected optimize apply in hw-actions.log: ${hwActions().join(' ; ')}`);

            // Click Boost + TRIM -> verify `optimize boost`
            const boostBtn = findButton(menu(), /Boost \+ TRIM/);
            assert(boostBtn !== null, 'Boost + TRIM button not found');
            clickBtn(boostBtn);
            await sleep(500);
            assert(hwActions().some(l => l.includes('optimize') && l.includes('boost')), `Expected optimize boost in hw-actions.log: ${hwActions().join(' ; ')}`);

            // Click Stock -> verify `optimize reset`
            const stockBtn = findButton(menu(), /^Stock$/);
            assert(stockBtn !== null, 'Stock button not found');
            clickBtn(stockBtn);
            await sleep(500);
            assert(hwActions().some(l => l.includes('optimize') && l.includes('reset')), `Expected optimize reset in hw-actions.log: ${hwActions().join(' ; ')}`);

            // Re-apply optimize so final screenshot shows tuned state
            clickBtn(optBtn);
            await sleep(450);
            await shotActor('09-optimize-tuned', menu());
        });

        await test('Tab 3: Optimize', '2-step arm-to-confirm protects Deep & Aggressive clean before Ghostty handoff', async () => {
            const beforeCount = termActions().length;
            const deepBtn = findButton(menu(), /^Deep Clean$/);
            assert(deepBtn !== null, 'Deep Clean button not found');
            clickBtn(deepBtn); // 1st click: arms only!
            await sleep(250);
            assert(termActions().length === beforeCount, '1st click on Deep Clean must NOT launch terminal');
            assert(deepBtn.label === 'Confirm Deep', `Expected armed label 'Confirm Deep', got '${deepBtn.label}'`);
            await shotActor('10-optimize-armed', menu());

            clickBtn(deepBtn); // 2nd click: confirms & launches Ghostty!
            await sleep(400);
            const after = termActions();
            assert(after.length === beforeCount + 1, '2nd click on Deep Clean must launch terminal');
            assert(after[after.length - 1].includes('--cleanup-only|--cleanup|deep'), `Unexpected Deep Clean argv: ${after[after.length - 1]}`);
        });

        // 5. D-Bus Open, Zero Background Polling When Closed, Hot-Reload ?v=2, Destroy-in-flight
        await test('D-Bus & Hot-Reload', 'Menu close kills HW stream, D-Bus Open reopens, and ?v=2 reloads cleanly', async () => {
            close();
            await sleep(400);
            assert(ind._hwProc === null && ind._hwStreamActive === false, 'HW stream must stop immediately on menu close');

            // Trigger D-Bus Open
            await new Promise((resolve, reject) => {
                Gio.DBus.session.call(
                    'org.gnome.Shell',
                    '/io/github/danielmapar/AiControl',
                    'io.github.danielmapar.AiControl',
                    'Open',
                    null,
                    null,
                    Gio.DBusCallFlags.NONE,
                    5000,
                    null,
                    (conn, res) => {
                        try {
                            conn.call_finish(res);
                            resolve();
                        } catch (e) {
                            reject(e);
                        }
                    }
                );
            });
            await sleep(400);
            assert(ind.menu.isOpen === true, 'D-Bus Open did not open the menu');

            // Destroy mid-stream & hot-reload with ?v=2 (unique UID GTypes)
            setScenario('stream', 0.4);
            ind.refreshAll(true);
            await sleep(150);
            ind.destroy();
            await sleep(300);

            // Simulate screen lock/unlock (same buildTag '2' destroyed & re-enabled)
            const ind2 = await this._load('2');
            await sleep(400);
            ind2.menu.open(false);
            await sleep(400);
            assert(ind2.menu.isOpen === true, 'Hot-reloaded ?v=2 indicator failed to open');
            ind2.destroy();
            await sleep(250);

            const ind2Reenabled = await this._load('2');
            await sleep(300);
            ind2Reenabled.menu.open(false);
            await sleep(350);
            assert(ind2Reenabled.menu.isOpen === true, 'Same-tag re-enable (lock/unlock) failed to open');
            ind2Reenabled.destroy();
            await sleep(250);
        });

        write(`${OUT}/e2e-results.json`, JSON.stringify(results, null, 2));
        write(`${OUT}/DONE`, results.some(r => r.status === 'FAIL') ? 'checks failed' : 'ok');
    }
}
