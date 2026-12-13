"""Restore an archived tool string locally without printing content.

Use the exact decoded tool text (not JSON-quoted and no extra newline)
as --preview, or pass its full SHA-256 as --preview-sha256. All paths
must be absolute. Output must be a fresh file under a private directory.
"""
import argparse
from contextlib import contextmanager
import hashlib
import os
from pathlib import Path
import re
import stat
import sys


def require(condition):
    if not condition:
        raise ValueError("archive verification failed")


def verify(fd, directory=False):
    info = os.fstat(fd)
    require(info.st_uid == os.geteuid())
    mode = stat.S_IMODE(info.st_mode)
    if directory:
        require(stat.S_ISDIR(info.st_mode) and mode == 0o700)
    else:
        require(stat.S_ISREG(info.st_mode) and mode in (0o600, 0o400))
        require(info.st_nlink == 1 and info.st_size <= 131072)
    return info


@contextmanager
def private_dir(path):
    require(path.is_absolute() and path.resolve(strict=True) == path)
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_DIRECTORY)
    try:
        verify(fd, directory=True)
        yield fd
    finally:
        os.close(fd)


def read_private(parent, name):
    fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=parent)
    with os.fdopen(fd, "rb") as stream:
        before = verify(fd)
        data = stream.read(131073)
        require(len(data) == before.st_size == verify(fd).st_size)
    return data


def restore(archive, preview_key, output):
    require(re.fullmatch("[a-f0-9]{64}", preview_key) is not None)
    with private_dir(archive) as source:
        matches = [f for f in os.listdir(source) if f.startswith(preview_key + ".")]
        require(len(matches) == 1)
        name = matches[0]
        require(re.fullmatch(r"[a-f0-9]{64}\.[a-f0-9]{64}\.txt", name) is not None)
        original = read_private(source, name)
        require(hashlib.sha256(original).hexdigest() == name.split(".")[1])
    with private_dir(output.parent) as folder:
        require(output.parent != archive)
        flags = os.O_WRONLY | os.O_NOFOLLOW | os.O_CREAT | os.O_EXCL
        with os.fdopen(os.open(output.name, flags, 0o600, dir_fd=folder), "wb") as target:
            verify(target.fileno())
            target.write(original)
            target.flush()
            os.fsync(target.fileno())
        require(read_private(folder, output.name) == original)
        os.fsync(folder)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archive", type=Path, required=True)
    keys = parser.add_mutually_exclusive_group(required=True)
    keys.add_argument("--preview", type=Path)
    keys.add_argument("--preview-sha256")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    try:
        require(sys.platform.startswith("linux"))
        key = args.preview_sha256
        if args.preview:
            with private_dir(args.preview.parent) as folder:
                key = hashlib.sha256(read_private(folder, args.preview.name)).hexdigest()
        restore(args.archive, key, args.output)
    except (OSError, ValueError, RuntimeError):
        sys.exit("Cannot restore: verify archive, owner-only permissions, key and fresh output.")


if __name__ == "__main__":
    main()
