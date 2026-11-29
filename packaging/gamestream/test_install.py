"""Installer regression: preserve an active library inode during native engine updates."""
from pathlib import Path
import os
import shutil
import subprocess
import tempfile

with tempfile.TemporaryDirectory(prefix='serein-install-check-') as temporary:
    root = Path(temporary)
    package = root / 'package'
    package.mkdir()
    shutil.copyfile('install.sh', package / 'install.sh')
    binary = package / 'serein'
    binary.write_text('#!/bin/sh\nexit 0\n')
    binary.chmod(0o755)
    engine = package / 'runtime' / 'moonlight'
    engine.mkdir(parents=True)
    library = engine / 'library-fixture.so'
    library.write_bytes(b'first native engine')
    environment = dict(os.environ, XDG_DATA_HOME=str(root / 'data'), XDG_BIN_HOME=str(root / 'bin'))
    def install():
        subprocess.run(['bash', str(package / 'install.sh')], env=environment,
                       check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    install()
    installed = root / 'data/serein-p2p/runtime/moonlight/library-fixture.so'
    with installed.open('rb') as active_library:
        library.write_bytes(b'updated native engine')
        install()
        if active_library.read() != b'first native engine':
            raise AssertionError('The update overwrote a library still held by an active process')
    if installed.read_bytes() != b'updated native engine':
        raise AssertionError('The new engine was not installed')
    if list((root / 'data/serein-p2p').glob('.runtime-*')):
        raise AssertionError('The installer retained a stale engine staging directory')
print('Native installer update regression passed (isolated XDG directories).')
