#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Apply a Linux patch series after checking the entire replay in a temporary tree."""

import argparse
from contextlib import ExitStack
import fcntl
import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import tempfile
from pathlib import Path


def patch_paths(series):
    paths = set()
    for entry in series:
        headers = []
        old_left = new_left = 0
        for line in entry['content'].splitlines():
            if old_left or new_left:
                if line.startswith('\\ No newline'):
                    continue
                if line.startswith(' '):
                    old_left -= 1
                    new_left -= 1
                elif line.startswith('-'):
                    old_left -= 1
                elif line.startswith('+'):
                    new_left -= 1
                else:
                    raise ValueError(f"invalid hunk in {entry['name']}")
                if old_left < 0 or new_left < 0:
                    raise ValueError(f"invalid hunk counts in {entry['name']}")
                continue
            hunk = re.match(r'^@@ -\d+(?:,(\d+))? \+\d+(?:,(\d+))? @@', line)
            if hunk:
                old_left = int(hunk.group(1)) if hunk.group(1) is not None else 1
                new_left = int(hunk.group(2)) if hunk.group(2) is not None else 1
            elif line.startswith(('--- ', '+++ ')):
                headers.append(line[4:].split('\t', 1)[0])
        if old_left or new_left:
            raise ValueError(f"truncated hunk in {entry['name']}")
        for header in headers:
            if header == '/dev/null':
                continue
            if not header.startswith(('a/', 'b/')):
                raise ValueError(f'unsupported patch path prefix: {header}')
            name = header[2:]
            path = Path(name)
            if path.is_absolute() or '..' in path.parts:
                raise ValueError(f'patch path escapes the Linux tree: {name}')
            paths.add(path)
    return paths


def apply_series(stage, series, reverse=False):
    for entry in reversed(series) if reverse else series:
        command = ['patch', '-p1', '--batch', '--force', '--fuzz=0', '--no-backup-if-mismatch']
        if reverse:
            command.append('-R')
        result = subprocess.run(command, cwd=stage, input=entry['content'], text=True,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        if result.returncode:
            raise ValueError(f"cannot {'reverse' if reverse else 'apply'} {entry['name']}:\n{result.stdout}")


def read_series(directory):
    series = []
    for path in sorted(directory.glob('*.patch')):
        content = path.read_text()
        if re.search(r'^(?:(?:new|deleted) file mode|(?:old|new) mode|index [^\n]+) (?:120000|160000)$', content, re.M):
            raise ValueError(f'unsupported symlink or gitlink patch: {path.name}')
        series.append(dict(name=path.name, content=content,
                           sha256=hashlib.sha256(content.encode()).hexdigest()))
    return series


def publish_replay(tree, stage, paths, originals, stamp, current, sources):
    """Publish checked contents and retain originals if rollback cannot finish."""
    # Allocate all replacement data, backup names and history before
    # removing any original source. Rollback relinks the original inodes,
    # so it never needs to copy their data after ENOSPC.
    prepared = []
    history_temp = None
    recovery_failed = False
    try:
        for path in sorted(paths):
            source, target = sources[path], stage / path
            if target.is_symlink() or any(parent.is_symlink() for parent in target.parents if parent != stage):
                raise ValueError(f'staged patch target is a symlink: {path}')
            staged = None
            if target.exists():
                fd = os.open(target, os.O_RDONLY | os.O_NOFOLLOW)
                with os.fdopen(fd, 'rb') as stream:
                    mode = os.fstat(stream.fileno()).st_mode
                    if not stat.S_ISREG(mode):
                        raise ValueError(f'staged patch target is not a regular file: {path}')
                    staged = (stream.read(), mode & 0o777)
            if staged is not None and originals[path] is not None and staged[0] == originals[path][0]:
                continue
            if not target.exists() and originals[path] is None:
                continue
            source.parent.mkdir(parents=True, exist_ok=True)
            item = dict(source=source, replacement=None, backup=None, backed=False, installed=False)
            item['original'] = originals[path]
            item['expected'] = staged[0] if staged is not None else None
            prepared.append(item)
            if staged is not None:
                fd, name = tempfile.mkstemp(prefix='.kernelet-new-', dir=source.parent)
                item['replacement'] = Path(name)
                with os.fdopen(fd, 'wb') as stream:
                    os.fchmod(stream.fileno(), staged[1])
                    stream.write(staged[0])
            if originals[path] is not None:
                fd, name = tempfile.mkstemp(prefix='.kernelet-original-', dir=source.parent)
                os.close(fd)
                item['backup'] = Path(name)

        fd, name = tempfile.mkstemp(prefix='.kernelet-history-', dir=stamp.parent)
        history_temp = Path(name)
        os.fchmod(fd, 0o644)
        with os.fdopen(fd, 'w') as stream:
            stream.write(json.dumps(dict(version=1, patches=current), indent=2) + '\n')

        try:
            for item in prepared:
                if item['backup'] is not None:
                    os.replace(item['source'], item['backup'])
                    item['backed'] = True
                    original = item['original']
                    if (item['backup'].is_symlink()
                            or item['backup'].read_bytes() != original[0]
                            or item['backup'].stat().st_mode & 0o777 != original[1]):
                        raise ValueError(f"Linux source changed during patch publication: {item['source']}; retry")
                if item['replacement'] is not None:
                    # Link publication refuses to overwrite a concurrently created path.
                    os.link(item['replacement'], item['source'])
                    item['installed'] = True
            for item in prepared:
                if item['backed'] and item['backup'].read_bytes() != item['original'][0]:
                    raise ValueError(f"Linux source edited through an open descriptor: {item['source']}; retry")
            os.replace(history_temp, stamp)
        except BaseException as error:
            failures = []
            for item in reversed(prepared):
                try:
                    if item['installed']:
                        if (item['source'].is_symlink()
                                or not item['source'].samefile(item['replacement'])
                                or item['source'].read_bytes() != item['expected']):
                            raise OSError('concurrent source edit; retaining both versions')
                        item['source'].unlink()
                    if item['backed']:
                        os.link(item['backup'], item['source'])
                        item['backup'].unlink()
                except OSError as rollback_error:
                    failures.append(f"{item['source'].resolve()}: {rollback_error}; backup {item['backup'].resolve() if item['backup'] else None}")
            if failures:
                recovery_failed = True
                raise OSError('patch rollback needs manual recovery: ' + '; '.join(failures)) from error
            raise
    finally:
        if history_temp is not None:
            history_temp.unlink(missing_ok=True)
        changed_backups = [item['backup'] for item in prepared
                           if item['backed'] and item['backup'].exists()
                           and item['backup'].read_bytes() != item['original'][0]]
        recovery_failed |= bool(changed_backups)
        for item in prepared:
            if item['replacement'] is not None:
                item['replacement'].unlink(missing_ok=True)
            if not recovery_failed and item['backup'] is not None:
                item['backup'].unlink(missing_ok=True)
        if changed_backups:
            paths = [str(path.resolve()) for path in changed_backups]
            raise ValueError(f'concurrent source edits retained for manual recovery: {paths}')


def replay(tree, patches, stamp):
    with ExitStack() as descriptors:
        root_fd = os.open(tree, os.O_DIRECTORY | os.O_NOFOLLOW)
        descriptors.callback(os.close, root_fd)
        anchored_stamp = Path(f'/proc/self/fd/{root_fd}') / stamp.name
        _replay(tree, patches, anchored_stamp, descriptors, root_fd)


def _replay(tree, patches, stamp, descriptors, root_fd):
    current = read_series(patches)
    previous = None
    if stamp.exists() and stamp.read_text().strip():
        history = json.loads(stamp.read_text())
        if history.get('version') != 1:
            raise ValueError('unsupported Linux patch history version')
        previous = history['patches']
        for entry in previous:
            if hashlib.sha256(entry['content'].encode()).hexdigest() != entry['sha256']:
                raise ValueError('corrupt Linux patch history')
        if previous == current:
            # Preserve manual Linux edits when the requested series did not change.
            stamp.touch()
            print('patch: series unchanged; preserving Linux source edits', flush=True)
            return

    paths = patch_paths(current + (previous or []))
    # Retained directory descriptors prevent ancestor symlinks from redirecting writes.
    originals = {}
    sources = {}
    for path in paths:
        parent_fd = root_fd
        for component in path.parts[:-1]:
            try:
                child_fd = os.open(component, os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent_fd)
            except FileNotFoundError:
                os.mkdir(component, dir_fd=parent_fd)
                child_fd = os.open(component, os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent_fd)
            descriptors.callback(os.close, child_fd)
            parent_fd = child_fd
        source = Path(f'/proc/self/fd/{parent_fd}') / path.name
        sources[path] = source
        if source.is_symlink():
            raise ValueError(f'patch target is a symlink or outside the Linux tree: {path}')
        originals[path] = (source.read_bytes(), source.stat().st_mode & 0o777) if source.exists() else None

    with tempfile.TemporaryDirectory(prefix='.kernelet-patch-', dir=tree.parent) as scratch:
        stage = Path(scratch) / 'tree'

        def reset_stage():
            if stage.exists():
                shutil.rmtree(stage)
            stage.mkdir()
            for path, original in originals.items():
                if original is not None:
                    target = stage / path
                    target.parent.mkdir(parents=True, exist_ok=True)
                    target.write_bytes(original[0])
                    target.chmod(original[1])

        if previous is not None:
            reset_stage()
            apply_series(stage, previous, reverse=True)
            apply_series(stage, current)
        else:
            # Older caches have an empty stamp. Discover an applied prefix by
            # replaying it in reverse order, so overlapping patches remain valid.
            first_error = None
            for count in range(len(current), -1, -1):
                reset_stage()
                try:
                    apply_series(stage, current[:count], reverse=True)
                    apply_series(stage, current)
                    break
                except ValueError as error:
                    if first_error is None:
                        first_error = error
            else:
                raise ValueError(f'Linux source does not match an applied patch prefix; '
                                 f'preserve local edits before recreating the build tree.\n{first_error}')

        # Preflight failures above never modify the real source tree.
        # Refuse to overwrite an edit made while the replay was being checked.
        for path, original in originals.items():
            source = sources[path]
            present = source.read_bytes() if source.exists() else None
            if source.is_symlink() or present != (original[0] if original is not None else None):
                raise ValueError(f'Linux source changed during patch replay: {path}; retry')
        publish_replay(tree, stage, paths, originals, stamp, current, sources)

    print(f'patch: checked and applied {len(current)} patches', flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--tree', type=Path, required=True)
    parser.add_argument('--patches', type=Path, required=True)
    parser.add_argument('--stamp', type=Path)
    args = parser.parse_args()
    tree, patches = args.tree.resolve(), args.patches.resolve()
    stamp = (args.stamp or tree / '.carrier-hooks-patch').resolve()
    if not tree.is_dir() or not patches.is_dir() or stamp.parent != tree:
        parser.error('tree and patches must exist; stamp must be directly inside the Linux tree')
    with (tree / '.kernelet-patches.lock').open('a') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        try:
            replay(tree, patches, stamp)
        except (ValueError, OSError) as error:
            parser.exit(1, f'patch: {error}\n')


if __name__ == '__main__':
    main()
