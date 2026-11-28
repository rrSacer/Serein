#!/usr/bin/env python3
"""Bundle the separate GPL adapter and its non-system shared libraries on Linux."""
from pathlib import Path
import re
import shutil
import subprocess
import sys

binary, destination = map(Path, sys.argv[1:])
moonlight = destination / 'moonlight'
(moonlight / 'lib').mkdir(parents=True, exist_ok=True)
shutil.copy2(binary, moonlight / 'serein-moonlight')
# Keep the ELF loader, libc and driver-specific GPU libraries on the host.
system = re.compile(r'^(ld-linux|lib(c|m|pthread|dl|rt|resolv)\.so|lib(GL|EGL|GLX|GLES|vulkan|cuda|nvidia))')
for line in subprocess.check_output(['ldd', str(binary)], text=True).splitlines():
    parts = line.split()
    if len(parts) >= 3 and parts[1] == '=>' and parts[2].startswith('/'):
        name, path = parts[0], Path(parts[2])
        if not system.match(name):
            shutil.copy2(path, moonlight / 'lib' / name)
launch = moonlight / 'launch'
launch.write_text('''#!/bin/sh
set -eu
runtime_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
export LD_LIBRARY_PATH="$runtime_dir/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
exec "$runtime_dir/serein-moonlight" "$@"
''')
launch.chmod(0o755)
shutil.copy2('native/gamestream/COPYING', moonlight / 'COPYING')
shutil.copy2('native/gamestream/README.md', moonlight / 'README.md')

# Own the Sunshine ELF directly: upstream AppRun forks instead of exec, and creates
# ~/.config/sunshine even when an isolated configuration was explicitly provided.
# Preserve all extracted libraries/assets/notices, replacing just this launcher.
sunshine_launch = destination / 'sunshine' / 'AppRun'
sunshine_launch.write_text("""#!/bin/sh
set -eu
APPDIR=$(CDPATH= cd -- \"$(dirname -- \"$0\")\" && pwd)
export APPDIR
cd \"$APPDIR\"
exec \"$APPDIR/usr/bin/sunshine\" \"$@\"
""")
sunshine_launch.chmod(0o755)
