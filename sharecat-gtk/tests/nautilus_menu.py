"""Run with the system Python and Nautilus 4 introspection packages."""
import sys
from pathlib import Path
from unittest.mock import patch
import gi
gi.require_version('Nautilus','4.0')
from gi.repository import Gio
sys.path.insert(0,str(Path(__file__).resolve().parents[1]/'desktop'))
from sharecat import ShareCatMenu

class Sample:
    def __init__(self, path, directory=False):
        self.file = Gio.File.new_for_uri(path)
        self.directory = directory
    def is_directory(self):
        return self.directory
    def get_uri_scheme(self):
        return self.file.get_uri_scheme()
    def get_location(self):
        return self.file

menu=ShareCatMenu()
assert not menu.get_file_items([])
assert not menu.get_file_items([Sample('file:///home/user',True)])
assert not menu.get_file_items([Sample('smb://host/document')])
items=menu.get_file_items([Sample('file:///home/user/one%20photo.png'), Sample('file:///home/user/2.png')])
assert items[0].props.label=='Send to phone…'
with patch.object(Gio.Subprocess,'new') as launch:
    items[0].activate()
    assert launch.call_args.args[0][1:]==['--pick','/home/user/one photo.png','/home/user/2.png']
print('Nautilus 4 menu and multi-file arguments passed')
