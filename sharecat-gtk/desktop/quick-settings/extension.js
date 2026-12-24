import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as QuickSettings from 'resource:///org/gnome/shell/ui/quickSettings.js';
import * as MessageTray from 'resource:///org/gnome/shell/ui/messageTray.js';
import {Listener} from './listener.js';

const clean = s => String(s ?? '').replace(/[\x00-\x1f\u202a-\u202e\u2066-\u2069]/g, ' ').slice(0, 170);

export default class ShareCat extends Extension {
    enable() {
        this._indicator = new QuickSettings.SystemIndicator();
        this._icon = this._indicator._addIndicator();
        this._icon.icon_name = 'phone-symbolic';
        this._tile = new QuickSettings.QuickMenuToggle({
            title: 'ShareCat', iconName: 'phone-symbolic', toggleMode: false,
        });
        const menu = this._tile.menu;
        menu.setHeader('phone-symbolic', 'ShareCat');
        this._accept = menu.addAction('Accept', () => this._answer(true));
        this._decline = menu.addAction('Decline', () => this._answer(false));
        this._clearOffer();
        menu.addAction('Open ShareCat', () => this._open([]));
        menu.addAction('Settings', () => this._open(['--settings']));
        this._tile.connect('clicked', () => {
            if (this._session) {
                this._clearOffer();
                this._session.stop();
                this._state('Stopping…');
            } else {
                this._start();
            }
        });
        this._indicator.quickSettingsItems.push(this._tile);
        Main.panel.statusArea.quickSettings.addExternalIndicator(this._indicator);
        this._state('Receive files');
    }

    _open(args) {
        Main.panel.statusArea.quickSettings.menu.close();
        const path = GLib.build_filenamev([GLib.get_home_dir(), '.local', 'bin', 'sharecat-gtk']);
        try {
            Gio.Subprocess.new([path, ...args], Gio.SubprocessFlags.NONE);
        } catch (e) {
            this._notice('Couldn’t open ShareCat', clean(e.message));
        }
    }

    _clearOffer() {
        this._pending = null;
        this._accept.hide();
        this._decline.hide();
        this._tile.menu.setHeader('phone-symbolic', 'ShareCat');
    }

    _answer(accept) {
        const answer = this._pending;
        if (!answer)
            return;
        this._clearOffer();
        this._noticeItem?.destroy();
        this._state(accept ? 'Receiving…' : 'Declining…');
        answer(accept);
    }

    _state(text) {
        this._tile.subtitle = text;
        this._tile.checked = Boolean(this._session);
        this._icon.visible = Boolean(this._session);
    }

    _notice(title, body, actions = []) {
        // A broken notification provider must not cancel the listening process.
        // Manual offers are also actionable in the quick settings menu.
        try {
            this._notify(title, body, actions);
        } catch (e) {
            console.error('ShareCat notification failed', e);
        }
    }

    _notify(title, body, actions) {
        this._noticeItem?.destroy();
        const source = MessageTray.getSystemSource();
        const item = new MessageTray.Notification({source, title, body, isTransient: !actions.length});
        this._noticeItem = item;
        item.connect('destroy', () => {
            if (this._noticeItem === item)
                this._noticeItem = null;
        });
        for (const [name, callback] of actions)
            item.addAction(name, callback);
        source.addNotification(item);
    }

    _start() {
        if (!this._tile || this._session)
            return;
        Main.panel.statusArea.quickSettings.menu.close();
        let blocked = false, declined = false, error = '', files = [];
        const path = GLib.build_filenamev([this.path, 'sharectl']);
        try {
            const session = new Listener(path, ev => {
                if (this._session !== session)
                    return;
                switch (ev.event) {
                case 'vpn_blocked':
                    blocked = true;
                    break;
                case 'listening':
                    this._state('Listening · Stop');
                    this._notice('Ready to receive', 'Choose ' + clean(ev.name) + ' on your phone. Tap the tile again to stop.');
                    break;
                case 'status':
                    if (ev.message?.startsWith('连接到 WiFi'))
                        this._state('Joining phone Wi-Fi…');
                    if (ev.message?.startsWith('连接到 WebSocket'))
                        this._state('Waiting for offer…');
                    break;
                case 'offer':
                    this._state(ev.automatic ? 'Receiving…' : 'Incoming files');
                    if (ev.automatic === false && !ev.enroll) {
                        this._pending = accept => {
                            declined = !accept;
                            session.answer(accept);
                        };
                        this._tile.menu.setHeader('phone-symbolic', 'From ' + clean(ev.sender),
                            clean(ev.file) + ' · ' + ev.count + ' file(s)');
                        this._accept.show();
                        this._decline.show();
                        this._notice('From ' + clean(ev.sender),
                            clean(ev.file) + ' · ' + ev.count + ' file(s) · Answer within 45 seconds', [
                                ['Decline', () => { if (this._session === session) this._answer(false); }],
                                ['Accept', () => { if (this._session === session) this._answer(true); }],
                            ]);
                    }
                    break;
                case 'progress':
                    this._state(ev.total > 0 ? 'Receiving ' + Math.min(100, Math.floor(100 * ev.received / ev.total)) + '%' : 'Receiving…');
                    break;
                case 'complete':
                    files = ev.files ?? [];
                    break;
                case 'error':
                    error = clean(ev.message);
                }
            }, (ok, reason) => {
                if (this._session !== session)
                    return;
                this._session = null;
                this._clearOffer();
                this._state('Receive files');
                this._noticeItem?.destroy();
                if (blocked)
                    this._notice('Turn off your VPN', 'Disconnect it before receiving files.', [['Check again', () => this._start()]]);
                else if (ok)
                    this._notice('Transfer complete', files.length === 1 ? clean(files[0]) : files.length + ' files saved');
                else if (!declined && !session.stopped)
                    this._notice('Couldn’t receive files', error || clean(reason) || 'Try again.');
            });
            this._session = session;
            this._state('Checking…');
        } catch (e) {
            this._notice('Couldn’t start ShareCat', clean(e.message));
        }
    }

    disable() {
        this._clearOffer();
        this._session?.stop();
        this._session = null;
        this._noticeItem?.destroy();
        this._tile.destroy();
        this._tile = null;
        this._indicator.destroy();
        this._indicator = null;
    }
}
