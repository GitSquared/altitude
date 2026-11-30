#!/usr/bin/env python3
"""Rewrites altitude config.toml files to the vocabulary that names a git identity.

    [projects.commits]   ->  [projects.git_identity]
    [[identities]]       ->  [[git_identities]]
    [interface] keyboard_hints  ->  shows_keyboard_hints
    [interface] animations      ->  shows_animations
    [[credentials]] label_auto  ->  is_label_generated

Run it before the new binary starts on a file, and do not start an older binary on
a rewritten one. altitude writes its settings back on load, so a binary that does
not know a key drops it from the file for good: a project loses its git identity,
a credential its generated label.

Only the lines that change are touched; comments, order, and multi-line strings
(a project's setup command) are left as written. Before writing, the file's parsed
contents are compared with what the rename should produce, and nothing is written
if they differ. The first rewrite keeps the original beside it as
<path>.bak-vocabulary. A file already rewritten is left alone, so running it twice
is harmless. A unified diff is printed for every file that changes.

Stop altitude first, then:

    python3 scripts/rename_config_keys.py PATH [PATH ...]

On the operator's own machine:

    python3 scripts/rename_config_keys.py ~/.config/altitude/config.toml

On a remote, every settings file the serve host keeps: its own, and the copy it
holds for each operator that sends it work. With the default directories on Linux
(ALTITUDE_CONFIG_DIR and ALTITUDE_DATA_DIR move them, and on macOS the data
directory is ~/Library/Application\\ Support/altitude):

    python3 scripts/rename_config_keys.py \\
        ~/.config/altitude/serve/config.toml \\
        ~/.local/share/altitude/serve/operators/*/config.toml
"""

import difflib
import os
import re
import sys
import tempfile
import tomllib

BACKUP_SUFFIX = ".bak-vocabulary"

TABLE_RENAMES = {
    "[projects.commits]": "[projects.git_identity]",
    "[[identities]]": "[[git_identities]]",
}

# Keys renamed inside the table they belong to, and only there.
KEY_RENAMES = {
    "[interface]": {
        "keyboard_hints": "shows_keyboard_hints",
        "animations": "shows_animations",
    },
    "[[credentials]]": {"label_auto": "is_label_generated"},
    # An inline form a hand-edited file may use instead of a sub-table.
    "[[projects]]": {"commits": "git_identity"},
    "": {"identities": "git_identities"},
}

HEADER = re.compile(r"^\s*(\[\[?[^\]]+\]\]?)\s*(#.*)?$")
KEY = re.compile(r"^(\s*)([A-Za-z0-9_-]+)(\s*=)")


def rewrite_text(source):
    lines = source.splitlines(keepends=True)
    table = ""
    open_quote = None
    rewritten = []
    for line in lines:
        if open_quote is not None:
            if line.count(open_quote) % 2 == 1:
                open_quote = None
            rewritten.append(line)
            continue
        header = HEADER.match(line)
        if header:
            table = re.sub(r"\s+", "", header.group(1))
            if table in TABLE_RENAMES:
                line = line.replace(header.group(1), TABLE_RENAMES[table], 1)
            rewritten.append(line)
            continue
        key = KEY.match(line)
        if key:
            renames = KEY_RENAMES.get(table, {})
            if key.group(2) in renames:
                line = key.group(1) + renames[key.group(2)] + line[key.end(2) :]
            value = line[key.end() :]
            for quote in ("'''", '"""'):
                if value.count(quote) % 2 == 1:
                    open_quote = quote
                    break
        rewritten.append(line)
    return "".join(rewritten)


def expected(parsed):
    renamed = dict(parsed)
    if "identities" in renamed:
        renamed["git_identities"] = renamed.pop("identities")
    interface = renamed.get("interface")
    if isinstance(interface, dict):
        interface = dict(interface)
        for old, new in KEY_RENAMES["[interface]"].items():
            if old in interface:
                interface[new] = interface.pop(old)
        renamed["interface"] = interface
    projects = []
    for project in renamed.get("projects", []):
        project = dict(project)
        if "commits" in project:
            project["git_identity"] = project.pop("commits")
        projects.append(project)
    if "projects" in renamed:
        renamed["projects"] = projects
    credentials = []
    for credential in renamed.get("credentials", []):
        credential = dict(credential)
        if "label_auto" in credential:
            credential["is_label_generated"] = credential.pop("label_auto")
        credentials.append(credential)
    if "credentials" in renamed:
        renamed["credentials"] = credentials
    return renamed


def write_private(path, contents, mode):
    directory = os.path.dirname(os.path.abspath(path))
    descriptor, temporary = tempfile.mkstemp(dir=directory, prefix=".rename-")
    try:
        with os.fdopen(descriptor, "w") as file:
            file.write(contents)
            file.flush()
            os.fsync(file.fileno())
        os.chmod(temporary, mode)
        os.replace(temporary, path)
    except BaseException:
        if os.path.exists(temporary):
            os.unlink(temporary)
        raise


def rewrite(path):
    with open(path) as file:
        source = file.read()
    result = rewrite_text(source)
    if result == source:
        print(f"{path}: already rewritten")
        return True
    if tomllib.loads(result) != expected(tomllib.loads(source)):
        print(f"{path}: the rewrite would change more than the keys; left as it was")
        return False
    backup = path + BACKUP_SUFFIX
    if os.path.exists(backup):
        print(f"{path}: {backup} already exists; move it aside to rewrite this file")
        return False
    mode = os.stat(path).st_mode & 0o777
    write_private(backup, source, mode)
    write_private(path, result, mode)
    sys.stdout.writelines(
        difflib.unified_diff(
            source.splitlines(keepends=True),
            result.splitlines(keepends=True),
            fromfile=backup,
            tofile=path,
        )
    )
    return True


def main(paths):
    if not paths:
        print(__doc__)
        return 2
    return 0 if all([rewrite(path) for path in paths]) else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
