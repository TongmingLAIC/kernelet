#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Exercise overlapping patch replay and preservation of manual Linux edits."""

import errno
import os
import difflib
import importlib.util
import json
import tempfile
import unittest
from unittest.mock import patch
from pathlib import Path

spec = importlib.util.spec_from_file_location('linux_patches', Path(__file__).with_name('apply-patches.py'))
linux_patches = importlib.util.module_from_spec(spec)
spec.loader.exec_module(linux_patches)


class LinuxPatchesTest(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        root = Path(self.temporary.name)
        self.tree, self.patches = root / 'tree', root / 'patches'
        self.tree.mkdir()
        self.patches.mkdir()
        self.stamp = self.tree / '.carrier-hooks-patch'
        self.original = 'value=base\n' + ''.join(f'line{i}=original\n' for i in range(10))
        (self.tree / 'source').write_text(self.original)

    def patch(self, name, old, new, target='source'):
        content = ''.join(difflib.unified_diff(old.splitlines(True), new.splitlines(True),
                                              fromfile='a/' + target if old else '/dev/null',
                                              tofile='b/' + target))
        (self.patches / name).write_text(content)

    def first(self):
        self.patch('01.patch', self.original, self.original.replace('base', 'one'))

    def replay(self):
        linux_patches.replay(self.tree, self.patches, self.stamp)

    def test_overlapping_series_is_idempotent(self):
        self.first()
        self.patch('02.patch', self.original.replace('base', 'one'), self.original.replace('base', 'two'))
        self.replay()
        self.assertEqual((self.tree / 'source').read_text(), self.original.replace('base', 'two'))
        modified = (self.tree / 'source').stat().st_mtime_ns
        self.replay()
        self.assertEqual((self.tree / 'source').stat().st_mtime_ns, modified)

    def test_legacy_applied_prefix_is_discovered(self):
        self.first()
        (self.tree / 'source').write_text(self.original.replace('base', 'one'))
        self.stamp.touch()
        self.patch('02.patch', self.original.replace('base', 'one'), self.original.replace('base', 'two'))
        self.replay()
        self.assertEqual((self.tree / 'source').read_text(), self.original.replace('base', 'two'))
        self.assertEqual(len(json.loads(self.stamp.read_text())['patches']), 2)

    def test_changed_patch_preserves_unrelated_edits(self):
        self.first()
        self.replay()
        (self.tree / 'source').write_text(self.original.replace('base', 'one').replace('line9=original', 'line9=manual'))
        self.patch('01.patch', self.original, self.original.replace('base', 'new'))
        self.replay()
        self.assertEqual((self.tree / 'source').read_text(), self.original.replace('base', 'new').replace('line9=original', 'line9=manual'))

    def test_unchanged_series_preserves_edits_inside_hunks(self):
        self.first()
        self.replay()
        (self.tree / 'source').write_text('manual Linux source\n')
        self.replay()
        self.assertEqual((self.tree / 'source').read_text(), 'manual Linux source\n')

    def test_conflicting_source_edit_is_preserved(self):
        self.first()
        self.replay()
        (self.tree / 'source').write_text('manual Linux source\n')
        old_history = self.stamp.read_bytes()
        self.patch('01.patch', self.original, self.original.replace('base', 'new'))
        with self.assertRaises(ValueError):
            self.replay()
        self.assertEqual((self.tree / 'source').read_text(), 'manual Linux source\n')
        self.assertEqual(self.stamp.read_bytes(), old_history)

    def test_failure_in_later_patch_changes_no_real_source(self):
        self.first()
        self.replay()
        old_source, old_history = (self.tree / 'source').read_bytes(), self.stamp.read_bytes()
        self.patch('02.patch', 'missing context\n', 'replacement\n')
        with self.assertRaises(ValueError):
            self.replay()
        self.assertEqual((self.tree / 'source').read_bytes(), old_source)
        self.assertEqual(self.stamp.read_bytes(), old_history)
        self.assertFalse(list(self.tree.rglob('*.rej')))

    def test_removed_patch_is_reversed(self):
        self.first()
        self.patch('02.patch', self.original.replace('base', 'one'), self.original.replace('base', 'two'))
        self.replay()
        (self.patches / '02.patch').unlink()
        self.replay()
        self.assertEqual((self.tree / 'source').read_text(), self.original.replace('base', 'one'))

    def test_created_file_is_removed_with_its_patch(self):
        self.patch('01.patch', '', 'new header\n', target='include/new.h')
        self.replay()
        self.assertEqual((self.tree / 'include/new.h').read_text(), 'new header\n')
        (self.patches / '01.patch').unlink()
        self.replay()
        self.assertFalse((self.tree / 'include/new.h').exists())

    def test_source_publication_failure_rolls_back_and_can_retry(self):
        self.first()
        self.replay()
        (self.tree / 'other').write_text('other=base\n')
        self.patch('01.patch', self.original, self.original.replace('base', 'new'))
        self.patch('02.patch', 'other=base\n', 'other=new\n', target='other')
        history = self.stamp.read_bytes()
        link = os.link

        def fail_source_install(source, destination):
            if Path(source).name.startswith('.kernelet-new-') and Path(destination).name == 'source':
                raise OSError(errno.ENOSPC, 'injected source publication failure')
            return link(source, destination)

        with patch.object(linux_patches.os, 'link', side_effect=fail_source_install):
            with self.assertRaises(OSError):
                self.replay()
        self.assertEqual((self.tree / 'source').read_text(), self.original.replace('base', 'one'))
        self.assertEqual((self.tree / 'other').read_text(), 'other=base\n')
        self.assertEqual(self.stamp.read_bytes(), history)
        self.replay()
        self.assertEqual((self.tree / 'source').read_text(), self.original.replace('base', 'new'))
        self.assertEqual((self.tree / 'other').read_text(), 'other=new\n')

    def test_history_publication_failure_restores_sources_and_removes_new_file(self):
        self.first()
        self.replay()
        history = self.stamp.read_bytes()
        self.patch('01.patch', self.original, self.original.replace('base', 'new'))
        self.patch('02.patch', '', 'new header\n', target='include/new.h')
        replace = os.replace

        def fail_history(source, destination):
            if Path(destination).name == self.stamp.name:
                raise OSError(errno.ENOSPC, 'injected history publication failure')
            return replace(source, destination)

        with patch.object(linux_patches.os, 'replace', side_effect=fail_history):
            with self.assertRaises(OSError):
                self.replay()
        self.assertEqual((self.tree / 'source').read_text(), self.original.replace('base', 'one'))
        self.assertFalse((self.tree / 'include/new.h').exists())
        self.assertEqual(self.stamp.read_bytes(), history)
        self.replay()
        self.assertEqual((self.tree / 'include/new.h').read_text(), 'new header\n')

    def test_history_failure_restores_deleted_file(self):
        self.patch('01.patch', '', 'new header\n', target='include/new.h')
        self.replay()
        history = self.stamp.read_bytes()
        (self.patches / '01.patch').unlink()
        replace = os.replace

        def fail_history(source, destination):
            if Path(destination).name == self.stamp.name:
                raise OSError(errno.ENOSPC, 'injected history publication failure')
            return replace(source, destination)

        with patch.object(linux_patches.os, 'replace', side_effect=fail_history):
            with self.assertRaises(OSError):
                self.replay()
        self.assertEqual((self.tree / 'include/new.h').read_text(), 'new header\n')
        self.assertEqual(self.stamp.read_bytes(), history)
        self.replay()
        self.assertFalse((self.tree / 'include/new.h').exists())

    def test_edit_during_preparation_is_preserved(self):
        self.first()
        self.replay()
        history = self.stamp.read_bytes()
        self.patch('01.patch', self.original, self.original.replace('base', 'new'))
        mkstemp = tempfile.mkstemp
        edited = self.original.replace('base', 'one').replace('line9=original', 'line9=concurrent')

        def edit_before_history(**kwargs):
            if kwargs.get('prefix') == '.kernelet-history-':
                (self.tree / 'source').write_text(edited)
            return mkstemp(**kwargs)

        with patch.object(linux_patches.tempfile, 'mkstemp', side_effect=edit_before_history):
            with self.assertRaises(ValueError):
                self.replay()
        self.assertEqual((self.tree / 'source').read_text(), edited)
        self.assertEqual(self.stamp.read_bytes(), history)
        self.replay()
        self.assertEqual((self.tree / 'source').read_text(), edited.replace('one', 'new'))

    def test_recreated_destination_is_preserved_with_recovery_backup(self):
        self.first()
        self.replay()
        history = self.stamp.read_bytes()
        self.patch('01.patch', self.original, self.original.replace('base', 'new'))
        link = os.link

        def recreate_before_install(source, destination):
            if Path(source).name.startswith('.kernelet-new-'):
                Path(destination).write_text('concurrent replacement\n')
            return link(source, destination)

        with patch.object(linux_patches.os, 'link', side_effect=recreate_before_install):
            with self.assertRaisesRegex(OSError, 'manual recovery'):
                self.replay()
        self.assertEqual((self.tree / 'source').read_text(), 'concurrent replacement\n')
        backups = list(self.tree.glob('.kernelet-original-*'))
        self.assertEqual(len(backups), 1)
        self.assertEqual(backups[0].read_text(), self.original.replace('base', 'one'))
        self.assertEqual(self.stamp.read_bytes(), history)

    def test_nonstandard_prefix_is_rejected_without_history(self):
        self.patch('01.patch', '', 'new header\n', target='include/new.h')
        file = self.patches / '01.patch'
        file.write_text(file.read_text().replace('b/include/new.h', 'linux-6.12/include/new.h'))
        with self.assertRaisesRegex(ValueError, 'unsupported patch path prefix'):
            self.replay()
        self.assertFalse(self.stamp.exists())
        self.assertFalse((self.tree / 'include/new.h').exists())

    def test_open_descriptor_edit_is_restored(self):
        self.first()
        self.replay()
        history = self.stamp.read_bytes()
        self.patch('01.patch', self.original, self.original.replace('base', 'new'))
        edited = self.original.replace('base', 'one').replace('line9=original', 'line9=concurrent')
        link = os.link
        with (self.tree / 'source').open('w') as writer:
            # Restore contents after opening with truncation, before preflight.
            writer.write(self.original.replace('base', 'one'))
            writer.flush()

            def edit_after_install(source, destination):
                result = link(source, destination)
                if Path(source).name.startswith('.kernelet-new-'):
                    writer.seek(0)
                    writer.write(edited)
                    writer.truncate()
                    writer.flush()
                return result

            with patch.object(linux_patches.os, 'link', side_effect=edit_after_install):
                with self.assertRaises(ValueError):
                    self.replay()
        self.assertEqual((self.tree / 'source').read_text(), edited)
        self.assertEqual(self.stamp.read_bytes(), history)

    def test_ancestor_swap_cannot_redirect_publication(self):
        self.patch('01.patch', '', 'original header\n', target='include/new.h')
        self.replay()
        self.patch('01.patch', '', 'updated header\n', target='include/new.h')
        outside = self.tree.parent / 'outside'
        outside.mkdir()
        (outside / 'new.h').write_text('original header\n')
        mkstemp = tempfile.mkstemp

        def swap_before_history(**kwargs):
            if kwargs.get('prefix') == '.kernelet-history-':
                (self.tree / 'include').rename(self.tree / 'old-include')
                (self.tree / 'include').symlink_to(outside, target_is_directory=True)
            return mkstemp(**kwargs)

        with patch.object(linux_patches.tempfile, 'mkstemp', side_effect=swap_before_history):
            self.replay()
        self.assertEqual((outside / 'new.h').read_text(), 'original header\n')
        self.assertEqual((self.tree / 'old-include/new.h').read_text(), 'updated header\n')

    def test_symlink_creation_patch_is_rejected_before_replay(self):
        outside = self.tree.parent / 'outside'
        outside.write_text('private contents\n')
        content = (f'diff --git a/source-link b/source-link\nnew file mode 120000\n'
                   f'--- /dev/null\n+++ b/source-link\n@@ -0,0 +1 @@\n+{outside}\n')
        (self.patches / '01.patch').write_text(content)
        with self.assertRaisesRegex(ValueError, 'unsupported symlink'):
            self.replay()
        self.assertFalse((self.tree / 'source-link').exists())
        self.assertFalse(self.stamp.exists())
        self.assertEqual(outside.read_text(), 'private contents\n')

    def test_header_like_source_lines_are_hunk_contents(self):
        (self.tree / 'source').write_text('-- old\n')
        self.patch('01.patch', '-- old\n', '++ new\n')
        self.replay()
        self.assertEqual((self.tree / 'source').read_text(), '++ new\n')

    def test_edit_during_history_publication_reports_retained_backup(self):
        self.first()
        self.replay()
        self.patch('01.patch', self.original, self.original.replace('base', 'new'))
        replace = os.replace
        edited = self.original.replace('base', 'one').replace('line9=original', 'line9=concurrent')
        with (self.tree / 'source').open('r+') as writer:
            def edit_during_commit(source, destination):
                if Path(destination).name == self.stamp.name:
                    writer.seek(0)
                    writer.write(edited)
                    writer.truncate()
                    writer.flush()
                return replace(source, destination)

            with patch.object(linux_patches.os, 'replace', side_effect=edit_during_commit):
                with self.assertRaisesRegex(ValueError, 'manual recovery'):
                    self.replay()
        self.assertEqual((self.tree / 'source').read_text(), self.original.replace('base', 'new'))
        backups = list(self.tree.glob('.kernelet-original-*'))
        self.assertEqual(len(backups), 1)
        self.assertEqual(backups[0].read_text(), edited)
        self.assertIn('value=new', json.loads(self.stamp.read_text())['patches'][0]['content'])

    def test_symlink_target_is_rejected(self):
        self.first()
        (self.tree / 'source').unlink()
        outside = self.tree.parent / 'outside'
        outside.write_text(self.original)
        (self.tree / 'source').symlink_to(outside)
        with self.assertRaises(ValueError):
            self.replay()
        self.assertEqual(outside.read_text(), self.original)


if __name__ == '__main__':
    unittest.main()
