// Sandboxed headless GNOME Shell 50/51 E2E test harness for AI Fedora Control Center.
// Exercises ALL 3 redesigned tabs (Updates 4-category view + drawer, Hardware [Cooling +
// untouched Max Temp Guard + Individual Fans drawer + Performance + confirmed Max Power +
// Lighting], Optimize [NVMe + Low-Latency Mode + Kernel drawer + calm Confirm/Cancel cleanup]),
// progressive NDJSON updater streaming, live 1 Hz hardware streaming, Ghostty argv handoff,
// D-Bus Open, hot-reload GType uniqueness (?v=2), destroy-in-flight, and screenshots.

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
            await test('Live Integration', 'Real Rust updater + direct Unix socket hardware stream into GNOME Shell 51', async () => {
                open();
                try {
                    await waitUntil(() => !ind._updLoading && (Boolean(ind._updError) || (ind._updSnap && (ind._updSnap.results?.length ?? 0) >= 20)), 60000, 250);
                } catch (e) {
                    const done = ind._updSnap?.results?.length ?? 0;
                    const pend = ind._updSnap?.pending?.join(',') ?? '';
                    throw new Error(`${e.message} (loading=${ind._updLoading} err=${ind._updError} done=${done} pending=[${pend}])`);
                }
                assert(!ind._updError, `Live updater error: ${ind._updError}`);
                await sleep(500);
                await shotActor('live-01-updates', menu());
                assert(ind._updSnap.results.length >= 20, 'Expected >=20 live updater results');

                ind.selectTab('hardware');
                await sleep(1200);
                await shotActor('live-02-hardware-cooling', menu());
                assert(ind._hwSnap !== null, 'Expected live hardware snapshot');

                const perfBtn = findButton(menu(), /^Performance$/);
                if (perfBtn) {
                    clickBtn(perfBtn);
                    await sleep(400);
                    await shotActor('live-03-hardware-perf', menu());
                }

                const lightBtn = findButton(menu(), /^Lighting$/);
                if (lightBtn) {
                    clickBtn(lightBtn);
                    await sleep(400);
                    await shotActor('live-04-hardware-lights', menu());
                }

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

        // 2. Tab 1 — Updates (unified 4-category click-to-expand view)
        await test('Tab 1: Updates', 'Streams progressive NDJSON frames into calm 4-category view & expands details', async () => {
            setScenario('stream', 0.2);
            ind._lastUpdFetchMs = 0;
            open();
            await waitUntil(() => !ind._updLoading && (ind._updSnap?.pending?.length ?? 0) === 0, 10000);
            await sleep(400);
            await shotActor('01-updates-healthy', menu());
            const txt = collectLabels(menu()).join(' ');
            assert(txt.includes('All up to date'), `Expected 'All up to date', got: ${txt.slice(0, 220)}`);
            assert(txt.includes('System & Drivers') && txt.includes('Apps & Runtimes')
                && txt.includes('Git Repositories') && txt.includes('AI Tools & Skills'),
                `Missing 4 category rows: ${txt.slice(0, 260)}`);
            assert(ind._hwStreamActive === true, 'Expected live hardware stream active while menu open');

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

        await test('Tab 1: Updates', 'Update All runs --cleanup none (no silent Trash deletion) & Reboot notice renders', async () => {
            setScenario('updates-dirty', 0.1);
            ind.refreshAll(true);
            await waitUntil(() => !ind._updLoading && ind._updSnap?.results?.some(r => r.id === 'dnf' && r.status === 'AVAILABLE'), 8000);
            await sleep(400);
            await shotActor('03-updates-available', menu());
            const txt = collectLabels(menu()).join(' ');
            assert(txt.includes('updates ready') || txt.includes('update ready'), `Expected updates ready headline, got: ${txt.slice(0, 220)}`);

            const updAllBtn = findButton(menu(), /^Update All$/);
            assert(updAllBtn !== null, 'Update All button not found');
            clickBtn(updAllBtn);
            await sleep(350);
            const tLogs = termActions();
            assert(tLogs.length >= 1 && tLogs[tLogs.length - 1].includes('--cleanup|none'),
                `Update All must pass --cleanup none, got: ${tLogs.join(' ; ')}`);

            setScenario('reboot', 0.1);
            ind._lastUpdFetchMs = 0;
            open();
            await waitUntil(() => !ind._updLoading && ind._updSnap?.reboot_required === true, 8000);
            await sleep(350);
            assert(collectLabels(menu()).join(' ').includes('Reboot Recommended'), 'Expected Reboot Recommended notice');
            await shotActor('04-updates-reboot', menu());
        });

        // 3. Tab 2 — Hardware (Boot-safe Max Temp Guard 60–80°C, Individual Fans drawer, Performance + confirmed Max Power, Lighting)
        await test('Tab 2: Hardware', 'Cooling enforces safe 60–80°C Max Temp Guard, expands Individual Fans, and tests Performance & Lighting', async () => {
            ind.selectTab('hardware');
            await sleep(800);
            await shotActor('05-hardware-cooling', menu());
            const hwTxt = collectLabels(menu()).join(' ');
            assert(hwTxt.includes('Max Temp Guard'), `Hardware tab missing Max Temp Guard card: ${hwTxt.slice(0, 260)}`);

            // Verify unsafe sub-60°C presets are completely gone!
            for (const bad of ['35', '40', '45', '55']) {
                assert(findButton(menu(), new RegExp(`^${bad}°C$`)) === null,
                    `Unsafe ${bad}°C preset must NOT exist in Max Temp Guard UI`);
            }

            // Verify safe Max Temp Guard presets work cleanly
            for (const c of ['60', '65', '70', '80']) {
                const capBtn = findButton(menu(), new RegExp(`^${c}°C$`));
                assert(capBtn !== null, `${c}°C Max Temp Guard button not found`);
                clickBtn(capBtn);
                await waitUntil(() => hwActions().some(l => l.includes('temp-cap') && l.includes(c)), 3000, 50);
            }

            // Expand Individual Fans drawer and verify per-fan Apply button
            const fansDrawerBtn = findButton(menu(), /Individual Fans/);
            assert(fansDrawerBtn !== null, 'Individual Fans drawer not found');
            clickBtn(fansDrawerBtn);
            await sleep(350);
            await shotActor('06-hardware-fans-open', menu());
            const applyBtn = findButton(menu(), /^Apply$/);
            assert(applyBtn !== null, 'Per-fan Apply button not found inside drawer');
            clickBtn(applyBtn);
            await sleep(300);
            clickBtn(fansDrawerBtn);
            await sleep(200);

            // Switch to Performance sub-tab: verify 'Custom' is NOT shown, and Max Power requires 2-step confirm
            const perfBtn = findButton(menu(), /^Performance$/);
            assert(perfBtn !== null, 'Performance sub-tab not found');
            clickBtn(perfBtn);
            await sleep(400);
            await shotActor('07-hardware-performance', menu());
            const perfTxt = collectLabels(menu()).join(' ');
            assert(!perfTxt.includes('Custom'), `Broken 'Custom' profile must not appear: ${perfTxt}`);

            const beforeUncap = hwActions().filter(l => l.startsWith('uncap')).length;
            const maxPwrBtn = findButton(menu(), /^Max Power$/);
            assert(maxPwrBtn !== null, 'Max Power button not found');
            clickBtn(maxPwrBtn); // 1st click: opens confirmation bar only!
            await sleep(300);
            assert(hwActions().filter(l => l.startsWith('uncap')).length === beforeUncap, '1st click on Max Power must NOT uncap immediately');
            const confirmUncap = findButton(menu(), /^Confirm Max Power$/);
            assert(confirmUncap !== null, 'Confirm Max Power button not shown');
            clickBtn(confirmUncap);
            await sleep(400);
            assert(hwActions().filter(l => l.startsWith('uncap')).length === beforeUncap + 1, '2nd click must execute uncap');

            // Switch to Lighting sub-tab
            const lightBtn = findButton(menu(), /^Lighting$/);
            assert(lightBtn !== null, 'Lighting sub-tab not found');
            clickBtn(lightBtn);
            await sleep(400);
            await shotActor('08-hardware-lighting', menu());
            const cyanBtn = findButton(menu(), /Cyan/);
            assert(cyanBtn !== null, 'Cyan lighting swatch not found');
            clickBtn(cyanBtn);
            await sleep(300);
        });

        // 4. Tab 3 — Optimize (Plain-English Speed Tuning + Kernel Drawer + Calm Confirm/Cancel Cleanup)
        await test('Tab 3: Optimize', 'Renders NVMe Storage, Low-Latency Mode, Kernel drawer & calm Deep Clean confirm', async () => {
            setScenario('updates-dirty', 0.1);
            ind.selectTab('optimize');
            ind.refreshAll(true);
            await waitUntil(() => !ind._updLoading, 8000);
            await sleep(450);
            await shotActor('09-optimize-overview', menu());
            const optTxt = collectLabels(menu()).join(' ');
            assert(optTxt.includes('NVMe Storage') && optTxt.includes('Low-Latency Mode') && optTxt.includes('Storage Cleanup'),
                `Optimize tab missing expected cards: ${optTxt.slice(0, 260)}`);

            // Enable Speed Tuning
            const optBtn = findButton(menu(), /Enable Speed Tuning|Restore Defaults/);
            assert(optBtn !== null, 'Speed Tuning toggle button not found');
            clickBtn(optBtn);
            await sleep(450);
            assert(hwActions().some(l => l.includes('optimize') && l.includes('apply')), 'Expected optimize apply');

            // Quick Boost
            const boostBtn = findButton(menu(), /^Quick Boost$/);
            assert(boostBtn !== null, 'Quick Boost button not found');
            clickBtn(boostBtn);
            await sleep(450);
            assert(hwActions().some(l => l.includes('optimize') && l.includes('boost')), 'Expected optimize boost');

            // Calm persistent inline confirmation for Deep Clean
            const beforeCount = termActions().length;
            const deepBtn = findButton(menu(), /^Deep Clean$/);
            assert(deepBtn !== null, 'Deep Clean button not found');
            clickBtn(deepBtn);
            await sleep(250);
            assert(termActions().length === beforeCount, '1st click on Deep Clean must NOT launch terminal');
            const confirmDeep = findButton(menu(), /^Confirm Deep Clean$/);
            assert(confirmDeep !== null, 'Confirm Deep Clean inline button not found');
            await shotActor('10-optimize-confirm-deep', menu());
            clickBtn(confirmDeep);
            await sleep(400);
            const after = termActions();
            assert(after.length === beforeCount + 1 && after[after.length - 1].includes('--cleanup-only|--cleanup|deep'),
                `Unexpected Deep Clean argv: ${after.join(' ; ')}`);
        });

        // 5. D-Bus Open, Zero Background Polling When Closed, Hot-Reload ?v=2, Destroy-in-flight
        await test('D-Bus & Hot-Reload', 'Menu close stops HW stream, D-Bus Open reopens, and ?v=2 reloads cleanly', async () => {
            close();
            await sleep(400);
            assert(ind._hwProc === null && ind._hwConn === null && ind._hwStreamActive === false,
                'HW stream must stop immediately on menu close');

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

            setScenario('stream', 0.4);
            ind.refreshAll(true);
            await sleep(150);
            ind.destroy();
            await sleep(300);

            const ind2 = await this._load('2');
            await sleep(400);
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
