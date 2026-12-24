// The Shell never parses human log lines or changes network settings.
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';

export class Listener {
    constructor(path, event, done) {
        this._event = event;
        this._done = done;
        this._proc = Gio.Subprocess.new([path, 'receive', '--vpn', 'require-off'],
            Gio.SubprocessFlags.STDIN_PIPE | Gio.SubprocessFlags.STDOUT_PIPE |
            Gio.SubprocessFlags.STDERR_SILENCE);
        this._stream = new Gio.DataInputStream({base_stream: this._proc.get_stdout_pipe()});
        this._read();
    }

    _read() {
        this._stream.read_line_async(GLib.PRIORITY_DEFAULT, null, (stream, result) => {
            try {
                const [line] = stream.read_line_finish_utf8(result);
                if (line !== null) {
                    const item = JSON.parse(line);
                    if (item.api !== 1)
                        throw new Error('Unsupported sharectl protocol');
                    this._ok = item.event === 'finished' && item.ok === true;
                    if (item.event === 'offer')
                        this._pending = item.automatic === false && !item.enroll;
                    if (!this.stopped)
                        this._event(item);
                    this._read();
                    return;
                }
            } catch (e) {
                this._error = e.message;
                this._proc.send_signal(15);
            }
            this._proc.wait_check_async(null, (proc, res) => {
                let success = false;
                try {
                    success = proc.wait_check_finish(res);
                } catch (e) {
                    this._error ??= e.message;
                }
                this._proc = null;
                this._done(Boolean(success && this._ok), this._error);
            });
        });
    }

    answer(accept) {
        if (!this._proc || !this._pending || this.stopped)
            return;
        this._pending = false;
        const data = new TextEncoder().encode(JSON.stringify({accept}) + '\n');
        this._proc.get_stdin_pipe().write_all_async(data, GLib.PRIORITY_DEFAULT, null,
            (stream, res) => {
                try {
                    stream.write_all_finish(res);
                } catch (e) {
                    this._error = e.message;
                    this.stop();
                }
            });
    }

    stop() {
        if (this._proc && !this.stopped) {
            this.stopped = true;
            this._proc.send_signal(15);
        }
    }
}
