// Test the actual extension callbacks without starting GNOME Shell or radios.
import {readFileSync} from 'node:fs';
import {runInNewContext} from 'node:vm';
import assert from 'node:assert/strict';
const source = readFileSync(new URL('../desktop/quick-settings/extension.js', import.meta.url), 'utf8')
    .replace(/^import .*$/gm, '').replace('export default class', 'class');
const answers = [], launches = [], actions = {};
let notify, failed = false;
class Menu {
    setHeader() {}
    addAction(label, callback) {
        return actions[label] = {callback, show() {this.visible = true;}, hide() {this.visible = false;}};
    }
}
const context = {
    Extension: class {},
    QuickSettings: {
        SystemIndicator: class {quickSettingsItems = []; _addIndicator() {return {};}},
        QuickMenuToggle: class {menu = new Menu(); connect(_, f) {this.click = f;}},
    },
    Main: {panel:{statusArea:{quickSettings:{menu:{close(){}},addExternalIndicator(){}}}}},
    GLib: {get_home_dir:()=>'/home/demo', build_filenamev:parts=>parts.join('/')},
    Gio: {SubprocessFlags:{NONE:0}, Subprocess:{new:args=>launches.push(args.join(' '))}},
    MessageTray: {
        getSystemSource:()=>({addNotification(item){notify = item;}}),
        Notification: class {
            constructor(){if(failed) throw Error('disabled');}
            connect(_, callback){this.onDestroy = callback;}
            destroy(){this.onDestroy();}
            addAction(label, callback){this[label] = callback;}
        },
    },
    Listener: class {
        constructor(_, event, done){this.event = event; this.done = done;}
        answer(v){answers.push(v);}
    },
};
const ext = runInNewContext(source + '\nnew ShareCat()', context);
ext.enable();
actions.Settings.callback();
assert.equal(launches[0], '/home/demo/.local/bin/sharecat-gtk --settings');
for (const mode of ['banner','menu','owner']) {
    ext._tile.click();
    const session = ext._session;
    session.event({event:'listening',name:'ShareCat'});
    failed = mode === 'menu';
    session.event({event:'offer',automatic:mode==='owner',sender:'Phone',file:'Photo',count:1});
    assert.equal(actions.Accept.visible, mode!=='owner');
    if (mode === 'banner') notify.Accept();
    if (mode === 'menu') actions.Decline.callback();
    assert.equal(actions.Accept.visible, false);
    session.done(true);
    failed = false;
}
assert.deepEqual(answers,[true,false]);
console.log('Tile settings, banner, menu fallback and owner passed');
