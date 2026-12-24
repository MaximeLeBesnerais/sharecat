import {Listener} from '../desktop/quick-settings/listener.js';
import GLib from 'gi://GLib';
const loop = new GLib.MainLoop(null,false);
let result;
const expected = ARGV[0];
let offered = false, blocked = false, completed = false;
const listener = new Listener(GLib.get_current_dir()+'/tests/mock-sharectl', ev => {
    if (ev.event === 'offer') {
        offered = true;
        if (expected === 'cancel')
            listener.stop();
        else
            listener.answer(expected === 'accept');
    }
    if (ev.event === 'vpn_blocked')
        blocked = true;
    if (ev.event === 'complete')
        completed = true;
}, ok => {
    result = ok === (expected === 'accept') && completed === ok && blocked === (expected === 'blocked') && offered !== blocked;
    loop.quit();
});
GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, 4, () => {listener.stop();loop.quit();return GLib.SOURCE_REMOVE;});
loop.run();
if (!result)
    throw new Error(expected + ' failed');
print(expected + ' passed');
