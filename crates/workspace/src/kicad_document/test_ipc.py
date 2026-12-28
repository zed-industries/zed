"""Run with the pinned KiCad Python, IEE_KICAD_CLI and STICKHUB demo."""

import os
from pathlib import Path
import shutil
import stat
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import ipc


class SymbolValueTest(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.source = Path(temp.name) / "original"
        self.staged = Path(temp.name) / "staged"

    def test_only_direct_value_changes(self):
        original = r'''(kicad_sch
          (lib_symbols (symbol (uuid "id") (property "Value" "old")))
          (symbol (uuid other) (property "Value" "old") (pin (uuid "id")))
          (symbol (property "Value2" "old") (property "Value" "ö(\"\\)" (effects (font bold)))
            (uuid "id") (property "Reference" "old") (nested (property "Value" "old"))))'''
        self.source.write_bytes(original.encode())
        ipc.stage_symbol_value(self.source, self.staged, "id", 'ö("\\)', 'Ω"\\')
        expected = original.replace(r'"ö(\"\\)"', r'"Ω\"\\"')
        self.assertEqual(self.staged.read_bytes(), expected.encode())

    def test_rejects_ambiguous_malformed_or_stale_values(self):
        field = '(property "Value" "old")'
        symbol = f'(symbol (uuid id) {field})'
        for body in [symbol * 2, symbol[:-1], symbol + ')(', symbol.replace('id id', 'id other'),
                     symbol.replace('old', 'stale'), symbol.replace('old"', 'old\\"'),
                     symbol.replace(field, field * 2), symbol.replace(field, '(uuid id)' + field),
                     symbol.replace('Value', 'Value2'), symbol.replace(field, f'(nested {field})')]:
            with self.subTest(body=body):
                self.source.write_text(f'(kicad_sch {body})')
                with self.assertRaises(ValueError):
                    ipc.stage_symbol_value(self.source, self.staged, 'id', 'old', 'new')
                self.assertFalse(self.staged.exists())
        self.source.write_text(f'(kicad_sch {symbol})')
        for value in ['line\nbreak', 'tab\t', 'nul\0']:
            with self.assertRaises(ValueError):
                ipc.stage_symbol_value(self.source, self.staged, 'id', 'old', value)
            self.assertFalse(self.staged.exists())


class StickHubTest(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        project = Path(temp.name).resolve() / 'project'
        shutil.copytree(os.environ['STICKHUB'], project)
        for path in [project, *project.rglob('*')]:
            path.chmod(path.stat().st_mode | stat.S_IWUSR)
        self.cli = os.environ['IEE_KICAD_CLI']
        self.path = project / 'StickHub.kicad_sch'

    def load_request(self):
        loaded = ipc.apply(self.path, self.cli, None)
        self.parts = {c['reference']: c for c in loaded['components']}
        self.assertEqual(self.parts['R1']['value'], '10k')
        return dict(id=self.parts['R1']['id'], revision=loaded['revision'], value='12k')

    def read_native(self):
        with ipc.open_design(self.path, self.cli, False) as (document, _, items):
            return ({k: ipc.component_state(item, False) for k, item in items.items()},
                    ipc.connectivity(document))

    def reject(self, request, error):
        original = self.path.read_bytes()
        with self.assertRaisesRegex(ValueError, error):
            ipc.apply(self.path, self.cli, request)
        self.assertEqual(self.path.read_bytes(), original)

    def test_round_trip(self):
        request = self.load_request()
        expected, nets = self.read_native()
        expected[request['id']]['value'] = '12k'
        result = ipc.apply(self.path, self.cli, request)
        self.assertNotEqual(result['revision'], request['revision'])
        self.assertEqual(ipc.apply(self.path, self.cli, None), result)
        self.assertEqual(self.read_native(), (expected, nets))
        self.reject(request, 'changed on disk')

    def test_lock_and_missing_request_id(self):
        request = self.load_request()
        for path in [self.path, self.path.with_suffix('.kicad_pro')]:
            lock = path.with_name(f'~{path.name}.lck')
            lock.touch()
            self.reject(request, 'KiCad is using')
            lock.unlink()
        self.reject(dict(request, id='missing'), 'no longer in the design')

    def test_rejects_changed_neighbor_or_id_on_disk(self):
        request = self.load_request()
        other = self.parts['R2']
        stage = ipc.stage_symbol_value

        def corrupt(source, staged, *args):
            stage(source, staged, *args)
            if replace_id:
                staged.write_bytes(staged.read_bytes().replace(
                    other['id'].encode(), b'8019ca34-5615-442a-8c00-84fb0db5ce12'))
            else:
                intermediate = staged.rename(staged.with_suffix('.original'))
                stage(intermediate, staged, other['id'], other['value'], 'changed')

        with patch.object(ipc, 'stage_symbol_value', corrupt):
            replace_id = False
            self.reject(request, rf"R2.*{other['id']}.*value.*changed.*Nothing was saved")
            replace_id = True
            self.reject(request, rf"missing ID {other['id']}.*Nothing was saved")

    def test_move_footprint(self):
        self.path = self.path.with_suffix('.kicad_pcb')
        loaded = ipc.apply(self.path, self.cli, None)
        with ipc.open_design(self.path, self.cli, True) as (_, _, items):
            key = next(k for k, item in items.items() if not item.locked)
        part = next(c for c in loaded['components'] if c['id'] == key)
        x, y = part['position']
        part['position'] = [round(x + 1, 6), y]
        ipc.apply(self.path, self.cli, dict(id=key, revision=loaded['revision'], position=part['position']))
        self.assertEqual(ipc.apply(self.path, self.cli, None)['components'], loaded['components'])


if __name__ == '__main__':
    unittest.main()
