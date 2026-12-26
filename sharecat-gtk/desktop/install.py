#!/usr/bin/env python3
"""Install user-local desktop entry points and enable the Quick Settings tile."""
import json
import os
from pathlib import Path
import shutil

root = Path(__file__).resolve().parent.parent
data = Path(os.environ.get('XDG_DATA_HOME') or Path.home()/'.local/share')
binary = root/'target/release/sharecat-gtk'
backend = root.parent/'sharecat/sharectl'
if not all(os.access(file,os.X_OK) for file in (binary,backend)):
    raise SystemExit('Build the GTK release and check the adjacent sharecat launcher first')
tile = root/'desktop/quick-settings'
uuid = json.loads((tile/'metadata.json').read_text())['uuid']
dest = data/'gnome-shell/extensions'/uuid
links = {
    Path.home()/'.local/bin/sharecat-gtk':binary,
    Path.home()/'.local/bin/sharecat':binary,
    dest/'sharectl':backend,
    data/'nautilus-python/extensions/sharecat.py':root/'desktop/sharecat.py',
}
for path,target in links.items():
    if (path.exists() or path.is_symlink()) and path.resolve()!=target:
        raise SystemExit(f'Existing installation at {path} belongs to another project')
if dest.exists() and not (dest/'sharectl').is_symlink():
    raise SystemExit(f'Unexpected extension directory: {dest}')
for path,target in links.items():
    path.parent.mkdir(parents=True,exist_ok=True)
    if not path.is_symlink():
        path.symlink_to(target)
for name in ('metadata.json','extension.js','listener.js'):
    shutil.copyfile(tile/name,dest/name)
# GNOME Shell's PATH can omit ~/.local/bin even when the login shell includes it.
entry = data/'applications/sharecat.desktop'
entry.parent.mkdir(parents=True,exist_ok=True)
launcher = Path.home()/'.local/bin/sharecat-gtk'
template = (root/'sharecat.desktop').read_text()
entry.write_text(template.replace('Exec=sharecat-gtk', f'Exec="{launcher}"'))
# Enable the extension for the current GNOME Shell session when possible.
import subprocess
try:
    subprocess.run(['gnome-extensions', 'enable', uuid], check=False,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
except OSError:
    pass
print(f'Installed and enabled {uuid} and the Files action. Sign out and back in if the tile is not visible yet.')
print('For Send, install the one-time privileged helper: sudo sharecat/scripts/install-privileged.sh "$USER"')
