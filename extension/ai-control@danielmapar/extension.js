// AI Control Center — hot-reloadable loader (GNOME Shell 50/51).
// Reads `ui-current` (e.g. "ui-20261210104000.js", written by install.sh) and passes its build tag
// to `ui.createIndicator(this, buildTag)` so modular tabs (`widgets.js`, `tab-updates.js`,
// `tab-hardware.js`, `tab-optimize.js`) all cache-bust cleanly on `gnome-extensions disable/enable`
// without requiring a logout.

import GLib from 'gi://GLib';

import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

export default class AiControlExtension extends Extension {
    enable() {
        this._generation = (this._generation ?? 0) + 1;
        const generation = this._generation;
        const modName = this._uiModule();
        const m = /^ui-(.+)\.js$/.exec(modName);
        const buildTag = m ? m[1] : '';

        import(`./${modName}`)
            .then(async ui => {
                if (generation !== this._generation)
                    return;
                const indicator = await ui.createIndicator(this, buildTag);
                if (generation !== this._generation) {
                    indicator?.destroy();
                    return;
                }
                this._indicator = indicator;
                Main.panel.addToStatusArea(this.uuid, this._indicator);
            })
            .catch(e => logError(e, 'ai-control: could not load the UI module'));
    }

    disable() {
        this._generation = (this._generation ?? 0) + 1;
        this._indicator?.destroy();
        this._indicator = null;
    }

    _uiModule() {
        try {
            const [, bytes] = GLib.file_get_contents(GLib.build_filenamev([this.path, 'ui-current']));
            const name = new TextDecoder().decode(bytes).trim();
            if (/^ui-[A-Za-z0-9._-]+\.js$/.test(name) &&
                GLib.file_test(GLib.build_filenamev([this.path, name]), GLib.FileTest.IS_REGULAR))
                return name;
        } catch (_e) {
            // fall through to default ui.js
        }
        return 'ui.js';
    }
}
