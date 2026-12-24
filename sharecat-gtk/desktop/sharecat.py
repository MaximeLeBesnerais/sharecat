"""Nautilus 4 context action. No discovery until the action is clicked."""
from pathlib import Path
from gi.repository import Gio, GObject, Nautilus


class ShareCatMenu(GObject.Object, Nautilus.MenuProvider):
    def get_file_items(self, files):
        if not files or any(f.is_directory() or f.get_uri_scheme() != 'file' for f in files):
            return []
        paths = [f.get_location().get_path() for f in files]
        if not all(paths):
            return []
        action = Nautilus.MenuItem(name='ShareCat::Send', label='Send to phone…',
                                   tip='Choose a nearby phone with Xiaomi Share',
                                   icon='phone-symbolic')
        action.connect('activate', self._open, paths)
        return [action]

    def _open(self, _item, paths):
        app = Path.home()/'.local/bin/sharecat-gtk'
        Gio.Subprocess.new([str(app), '--pick', *paths], Gio.SubprocessFlags.NONE)
