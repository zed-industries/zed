"""Private bridge between the native inspector and KiCad 11's headless IPC server."""

from contextlib import ExitStack, contextmanager
import hashlib
import json
import os
from pathlib import Path
import re
import reprlib
import signal
import stat
import sys
from tempfile import TemporaryDirectory


def file_status(path):
    status = path.lstat()
    if not stat.S_ISREG(status.st_mode) or path.resolve(strict=True) != path:
        raise ValueError(f"The path to {path.name} changed or is not a regular file.")
    return status


def revision(path, copy_to=None):
    status = file_status(path)
    digest = hashlib.sha256()
    with ExitStack() as stack:
        source = stack.enter_context(path.open("rb"))
        if not os.path.samestat(status, os.fstat(source.fileno())):
            raise ValueError(f"{path.name} was replaced while opening it.")
        if copy_to is not None:
            destination = stack.enter_context((copy_to / path.name).open("xb"))
        while chunk := source.read(1024 * 1024):
            digest.update(chunk)
            if copy_to is not None:
                destination.write(chunk)
    return digest.hexdigest()


def project_revision(path, copy_to=None):
    project = path.with_suffix(".kicad_pro")
    if not os.path.lexists(project):
        return None
    return revision(project, copy_to)


def ensure_unlocked(path):
    for name in (path.name, path.with_suffix(".kicad_pro").name):
        if os.path.lexists(path.with_name(f"~{name}.lck")):
            raise ValueError(
                "KiCad is using this project. Wait for its preview or check to finish, "
                "or close it in KiCad, then reload."
            )


def ensure_writable(path, status):
    if status.st_nlink != 1:
        raise ValueError("Saving a hard-linked design is not supported.")
    if not status.st_mode & stat.S_IWUSR or not os.access(path, os.W_OK):
        raise ValueError("The design file is read-only.")


@contextmanager
def open_design(path, cli, board):
    from kipy import KiCad

    with KiCad(headless=True, kicad_cli_path=cli, file_path=str(path), timeout_ms=15000) as api:
        if board:
            document = scope = api.get_board()
            items = document.get_footprints()
        else:
            document = api.get_schematic()
            sheets = iter(document.iter_sheets())
            root = next(sheets, None)
            if root is None or next(sheets, None) is not None or document.get_sheet_symbols():
                raise ValueError(
                    "Editing is limited to single-sheet schematics. Preview and ERC are still available."
                )
            scope = document.for_sheet(root)
            items = scope.get_symbols()

        by_id = {item.id.value: item for item in items}
        if not all(by_id) or len(by_id) != len(items):
            raise ValueError("KiCad returned missing or duplicate component IDs.")
        yield document, scope, by_id


def connectivity(document):
    # KiCad does not guarantee the order of nets or their members.
    return sorted(
        (net.name, sorted(member.value for sheet in net.sheets for member in sheet.items))
        for net in document.get_netlist()
    )


def component_state(item, board):
    library_id = item.definition.id
    position = item.position
    state = dict(
        reference=item.reference_field.text.value, value=item.value_field.text.value,
        library=library_id.library, name=library_id.name,
        x=position.x, y=position.y, locked=item.locked,
    )
    if board:
        state.update(layer=item.layer, orientation=item.orientation.degrees,
                     sheet_path=tuple(key.value for key in item.sheet_path.path))
    else:
        transform = item.transform
        state.update(footprint=item.footprint_field.text.value, unit=item.unit,
                     path=tuple(key.value for key in item.path.path),
                     orientation=transform.orientation, mirror_x=transform.mirror_x,
                     mirror_y=transform.mirror_y)
    return state


def verify_components(expected, reopened, board):
    if expected.keys() != reopened.keys():
        missing = expected.keys() - reopened.keys()
        reason = (f"missing ID {min(missing)}" if missing else
                  f"unexpected ID {min(reopened.keys() - expected.keys())}")
        raise ValueError(f"Reopened components: {reason}. Nothing was saved.")
    for key in sorted(expected):
        actual = component_state(reopened[key], board)
        for field, value in expected[key].items():
            if actual[field] != value:
                raise ValueError(
                    f"Reopened {reprlib.repr(expected[key]['reference'])} ({key}) differs "
                    f"in {field}: expected {reprlib.repr(value)}, got "
                    f"{reprlib.repr(actual[field])}. Nothing was saved."
                )


# Keep byte offsets, including through escaped quotes and multiline strings.
_TOKEN = re.compile(rb'\s+|[()]|"(?:[^"\\]|\\.)*"|[^\s()"]+', re.DOTALL)


def stage_symbol_value(source, staged, symbol_id, old_value, value):
    if re.search(r"[\x00-\x1f\x7f-\x9f]", value):
        raise ValueError("Symbol values cannot contain control characters. Nothing was saved.")
    data = source.read_bytes()
    invalid = ValueError("Malformed or ambiguous schematic symbol or Value. Nothing was saved.")
    stack = []
    root_seen = False
    target = None
    offset = 0
    for token in _TOKEN.finditer(data):
        if token.start() != offset:
            raise invalid
        offset = token.end()
        text = token.group()
        if text.isspace():
            continue
        if text == b"(":
            if not stack:
                if root_seen:
                    raise invalid
                root_seen = True
            elif not stack[-1]:
                raise invalid
            if len(stack) == 1:
                ids, values = [], []
            stack.append([])
        elif not stack or not stack[-1] and text == b")":
            raise invalid
        elif text == b")":
            fields = stack.pop()
            kind = fields[0].group()
            if not stack and kind != b"kicad_sch":
                raise invalid
            if len(stack) == 2 and stack[-1][0].group() == b"symbol":
                if kind == b"uuid":
                    if len(fields) != 2:
                        raise invalid
                    ids.append(fields[1].group().strip(b'"').decode())
                elif kind == b"property":
                    if len(fields) != 3 or not fields[1].group().startswith(b'"'):
                        raise invalid
                    if json.loads(fields[1].group()) == "Value":
                        values.append(fields[2])
            elif len(stack) == 1 and kind == b"symbol":
                if len(ids) != 1:
                    raise invalid
                if ids[0] == symbol_id:
                    if target is not None or len(values) != 1:
                        raise invalid
                    target = values[0]
        elif len(stack) <= 3 or not stack[-1]:
            stack[-1].append(token)

    if stack or offset != len(data) or target is None or json.loads(target.group()) != old_value:
        raise invalid
    with staged.open("xb") as output:
        output.write(memoryview(data)[:target.start()])
        output.write(json.dumps(value, ensure_ascii=False).encode())
        output.write(memoryview(data)[target.end():])


def stage_edit(document, scope, items, board, request, source, staged):
    from kipy.geometry import Vector2

    item = items.get(request["id"])
    if item is None:
        raise ValueError("That component is no longer in the design. Reload its components.")
    if item.locked:
        raise ValueError("This component is locked in KiCad.")
    nets = None if board else connectivity(document)
    if board:
        expected = Vector2.from_xy_mm(*request["position"])
        if expected == item.position:
            raise ValueError("The footprint position is unchanged at KiCad's precision.")
        item.position = expected
    else:
        expected = request["value"]
        old_value = item.value_field.text.value
        if expected == old_value:
            raise ValueError("The symbol value is unchanged.")
        item.value_field.text.value = expected

    # Capture the intended state before the server can normalize or change other items.
    components = {key: component_state(component, board) for key, component in items.items()}
    updated, = scope.update_items(item)
    result = updated.position if board else updated.value_field.text.value
    if updated.id.value != request["id"] or result != expected:
        raise ValueError("KiCad did not apply the requested change. Nothing was saved.")
    if board:
        document.save_as(str(staged), include_project=False)
    else:
        # KiCad 11 Save As can replace the edited symbol's library ID with
        # a local alias. Keep the original bytes outside the validated value.
        stage_symbol_value(source, staged, request["id"], old_value, expected)
    return components, nets


def describe(item, board):
    component = dict(
        id=item.id.value,
        reference=item.reference_field.text.value,
        value=item.value_field.text.value,
    )
    if board:
        component["position"] = [item.position.x / 1e6, item.position.y / 1e6]
    return component


def snapshot(items, board, rev):
    return {
        "revision": rev,
        "components": sorted((describe(item, board) for item in items),
                             key=lambda item: (item["reference"], item["id"])),
    }


def apply(path, cli, request):
    path = Path(path)
    if path.suffix.lower() not in (".kicad_pcb", ".kicad_sch"):
        raise ValueError("Expected a KiCad board or schematic.")
    board = path.suffix.lower() == ".kicad_pcb"
    original = file_status(path)
    ensure_unlocked(path)
    if request is not None:
        ensure_writable(path, original)

    # GPUI's macOS dispatch workers block SIGTERM. The SDK uses it to stop
    # its child server, which otherwise needs SIGKILL and leaves a project lock.
    if os.name == "posix":
        signal.pthread_sigmask(signal.SIG_UNBLOCK, {signal.SIGTERM})

    # Even loading a design can create project files or locks. Give both servers
    # private copies with the native basename, never the user's project to write.
    with TemporaryDirectory(prefix=".iee-kicad-", dir=path.parent) as stage:
        stage = Path(stage)
        source = stage / "source"
        source.mkdir()
        before = revision(path, source)
        if request is not None and before != request["revision"]:
            raise ValueError("The design changed on disk. Reload its components before saving.")
        project = project_revision(path, source)
        staged = stage / path.name
        with open_design(source / path.name, cli, board) as (document, scope, items):
            if request is None:
                if revision(path) != before or project_revision(path) != project:
                    raise ValueError("The design changed while loading. Reload its components.")
                return snapshot(items.values(), board, before)
            components, nets = stage_edit(document, scope, items, board, request, source / path.name, staged)

        new_revision = revision(staged)
        if new_revision == before:
            raise ValueError("KiCad returned an unchanged design. Nothing was saved.")
        if project_revision(path, stage) != project:
            raise ValueError("Project settings changed while saving. Reload the design.")
        with open_design(staged, cli, board) as (document, _, reopened):
            verify_components(components, reopened, board)
            if not board and connectivity(document) != nets:
                raise ValueError("Schematic connectivity changed on reopen. Nothing was saved.")
            result = snapshot(reopened.values(), board, new_revision)

        if revision(staged) != new_revision or staged.stat().st_nlink != 1:
            raise ValueError("The staged design changed during verification. Nothing was saved.")
        staged.chmod(stat.S_IMODE(original.st_mode))
        if project_revision(path) != project or revision(path) != before:
            raise ValueError("The design or project changed on disk. Reload before saving.")
        current = file_status(path)
        ensure_writable(path, current)
        if not os.path.samestat(original, current) or current.st_mode != original.st_mode:
            raise ValueError("The design was replaced or its permissions changed. Reload before saving.")
        ensure_unlocked(path)
        os.replace(staged, path)
        return result


if __name__ == "__main__":
    try:
        cli, path, request = sys.argv[1:]
        print(json.dumps(apply(path, cli, json.loads(request))))
    except (ImportError, TypeError) as error:
        sys.exit(f"The KiCad 11 Python IPC client is incompatible: {error}")
    except Exception as error:
        sys.exit(str(error) or type(error).__name__)
