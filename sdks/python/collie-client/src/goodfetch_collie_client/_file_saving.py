"""The program's side of file saving (ADR 0116): a file is written whole or not at all.

Its bytes go into a hidden temporary file beside the path,
`.<name>.<random>.partial`, which is synced, then renamed over the path,
missing folders made first and a file there replaced. A failure, a
cancellation or a deadline removes the temporary file, so the path holds
the whole file or what it held before. A failure the path causes is told
from one of the storage by the OS's error, raised as `path_not_writable`
or `file_write_failed` with side `program`, the `OSError` chained as the
cause. Once the rename replaces the path, a folder-sync failure raises
nonretryable `file_write_failed` with side `program`, `replaced: True`,
and `durability: "uncertain"` without rolling back the installed file. An
Attached engine writes the path itself under the same rule; a Daemon
(local or remote) streams the bytes, under credits, and this writes them.
TypeScript's `file-saving.ts` is its twin.
"""

from __future__ import annotations

import binascii
import contextlib
import errno
import os
import re
import secrets
import shutil
import stat
import struct
import sys
import unicodedata
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, BinaryIO, NoReturn, Protocol, cast

import anyio
import anyio.to_thread

from goodfetch_collie_client._framing import object_members
from goodfetch_collie_client.generated.errors import (
    EngineOutputInvalidError,
    FileWriteFailedError,
    PathNotWritableError,
)

if TYPE_CHECKING:
    from collections.abc import AsyncIterable, Awaitable, Callable, Iterator, Mapping

    from goodfetch_collie_client.connection import ClientConnection
    from goodfetch_collie_client.goodfetch_error import GoodfetchError

CHUNKS_AHEAD = 16
"""How many `$/chunk` notifications the engine may send ahead of those written."""

BASE64_DECODE_SLICE_CHARS = 64 * 1024
"""Maximum base64 characters decoded per incremental write slice (48 KiB raw)."""

_NON_BASE64 = re.compile(r"[^A-Za-z0-9+/=]+")

_PATH_REASONS = frozenset(
    {
        "permission_denied",
        "read_only_filesystem",
        "is_a_directory",
        "not_a_directory",
        "invalid_filename",
        "file_too_large",
        "not_found",
    }
)
"""The reasons ADR 0116 gives `path_not_writable`; every other one is the storage's."""

_REASONS: dict[int, str] = {
    errno.ENOSPC: "storage_full",
    errno.EACCES: "permission_denied",
    errno.EPERM: "permission_denied",
    errno.EROFS: "read_only_filesystem",
    errno.EISDIR: "is_a_directory",
    errno.ENOTDIR: "not_a_directory",
    errno.ENAMETOOLONG: "invalid_filename",
    errno.EFBIG: "file_too_large",
    errno.ENOENT: "not_found",
}
"""ADR 0116's reason for each `errno` a file write meets; any other is `other`."""
if hasattr(errno, "EDQUOT"):
    _REASONS[errno.EDQUOT] = "quota_exceeded"

_WINDOWS_REASONS: dict[int, str] = {
    2: "not_found",  # ERROR_FILE_NOT_FOUND
    3: "not_found",  # ERROR_PATH_NOT_FOUND
    5: "permission_denied",  # ERROR_ACCESS_DENIED
    19: "read_only_filesystem",  # ERROR_WRITE_PROTECT
    39: "storage_full",  # ERROR_HANDLE_DISK_FULL
    112: "storage_full",  # ERROR_DISK_FULL
}
"""ADR 0116's reason for each Windows error code, read before `errno`."""

_WINDOWS_NAMES: dict[int, str] = {
    2: "ERROR_FILE_NOT_FOUND",
    3: "ERROR_PATH_NOT_FOUND",
    5: "ERROR_ACCESS_DENIED",
    19: "ERROR_WRITE_PROTECT",
    39: "ERROR_HANDLE_DISK_FULL",
    112: "ERROR_DISK_FULL",
}

_FILE_ATTRIBUTE_HIDDEN = 0x2
_FILE_ATTRIBUTE_NORMAL = 0x80

_NAME_MAX_BYTES = 255
_FORBIDDEN_CHARS = frozenset('<>"|?*')
_RESERVED_NAMES = frozenset(
    {
        "CON",
        "PRN",
        "AUX",
        "NUL",
        "COM0",
        "COM1",
        "COM2",
        "COM3",
        "COM4",
        "COM5",
        "COM6",
        "COM7",
        "COM8",
        "COM9",
        "COM\u00b9",
        "COM\u00b2",
        "COM\u00b3",
        "LPT0",
        "LPT1",
        "LPT2",
        "LPT3",
        "LPT4",
        "LPT5",
        "LPT6",
        "LPT7",
        "LPT8",
        "LPT9",
        "LPT\u00b9",
        "LPT\u00b2",
        "LPT\u00b3",
        "CONIN$",
        "CONOUT$",
    }
)
_SEGMENT_SPLIT = re.compile(r"[\\/]")


def _is_separator(character: str) -> bool:
    return character in {"/", "\\"}


def _is_reserved_name(part: str) -> bool:
    stem = part.split(".", 1)[0].rstrip(" ")
    return stem.upper() in _RESERVED_NAMES


def _strip_host_root(text: str) -> tuple[str | None, str | None]:
    """Strips a host-native root prefix or returns `(None, issue)`."""
    if len(text) >= 2 and _is_separator(text[0]) and _is_separator(text[1]):
        if len(text) >= 4 and text[2] == "?" and _is_separator(text[3]):
            return None, "it uses a Windows verbatim path prefix (`\\\\?\\`)"
        if len(text) >= 4 and text[2] == "." and _is_separator(text[3]):
            return None, "it uses a Windows device namespace prefix (`\\\\.\\`)"
        return None, "it uses a UNC path prefix (`\\\\`)"
    if _is_separator(text[0]):
        if text[0] == "\\" and sys.platform != "win32":
            return None, "it contains a disallowed path separator"
        return text[1:], None
    if len(text) >= 2 and text[0].isascii() and text[0].isalpha() and text[1] == ":":
        if sys.platform == "win32" and len(text) >= 3 and _is_separator(text[2]):
            return text[3:], None
        return None, "it names a Windows drive path"
    return text, None


def _segment_issue(part: str) -> str | None:
    if part in {"", "."}:
        return "it names no file"
    if part == "..":
        return "it contains a parent traversal (`..`)"
    if ":" in part:
        return "it contains a colon (alternate data stream)"
    if any(ch in _FORBIDDEN_CHARS for ch in part):
        return "it contains a character forbidden on Windows"
    if part.endswith((".", " ")):
        return "a path segment ends with a dot or space"
    if _is_reserved_name(part):
        return "it uses a Windows reserved device name"
    if len(part.encode("utf-8")) > _NAME_MAX_BYTES:
        return "a path segment exceeds 255 bytes"
    if not unicodedata.is_normalized("NFC", part):
        return "it is not in Unicode composed form (NFC)"
    return None


def _check_save_path(text: str) -> str | None:
    """Checks `text` against portable save-path rules (ADRs 0067 and 0116)."""
    if not text:
        return "it names no file"
    if any(unicodedata.category(ch) == "Cc" for ch in text):
        return "it contains a control character"
    if text.endswith(("/", "\\")):
        return "it names no file"
    tail, root_error = _strip_host_root(text)
    if root_error is not None:
        return root_error
    if not tail:
        return "it names no file"
    parts = _SEGMENT_SPLIT.split(tail)
    last_index = len(parts) - 1
    for index, part in enumerate(parts):
        if part == "." and index < last_index:
            continue
        issue = _segment_issue(part)
        if issue is not None:
            return issue
    if sys.platform != "win32" and "\\" in tail:
        return "it contains a disallowed path separator"
    return None


def _assert_save_path(given: str, call: str) -> None:
    issue = _check_save_path(given)
    if issue is not None:
        _raise(_Failure("invalid_filename", None, issue, None), given, call)


def _check_relative_path(rel_path: str) -> str | None:
    """Checks a relative entry path in a `GFSE` bundle (`PathShape::RelativePath`)."""
    if not rel_path:
        return "it names no file"
    if any(unicodedata.category(ch) == "Cc" for ch in rel_path):
        return "it contains a control character"
    if _is_separator(rel_path[0]):
        return "it is an absolute path outside its folder"
    if (
        len(rel_path) >= 2
        and rel_path[0].isascii()
        and rel_path[0].isalpha()
        and rel_path[1] == ":"
    ):
        return "it names a Windows drive path"
    if not unicodedata.is_normalized("NFC", rel_path):
        return "it is not in Unicode composed form (NFC)"
    if "\\" in rel_path:
        return "it contains a disallowed path separator"
    for part in rel_path.split("/"):
        issue = _segment_issue(part)
        if issue is not None:
            return issue
    return None


@dataclass(frozen=True)
class _Failure:
    """A failure as ADR 0116 tells it: its reason, the OS's name for it, the error."""

    reason: str
    os_code: str | None
    message: str
    cause: BaseException | None


def _failure_of(error: OSError, doing: str) -> _Failure:
    winerror = getattr(error, "winerror", None)
    if isinstance(winerror, int) and winerror in _WINDOWS_REASONS:
        reason = _WINDOWS_REASONS[winerror]
        os_code: str | None = _WINDOWS_NAMES[winerror]
    elif error.errno is not None:
        reason = _REASONS.get(error.errno, "other")
        os_code = errno.errorcode.get(error.errno)
    else:
        reason, os_code = "other", None
    return _Failure(reason, os_code, f"could not {doing}: {error}", error)


def _path_fix(call: str, reason: str) -> str:
    fixes = {
        "is_a_directory": f"Give `{call}` a file name, not a folder.",
        "not_a_directory": (
            f"Give `{call}` a path whose parent folders are folders, not files."
        ),
        "invalid_filename": f"Give `{call}` a file name this filesystem accepts.",
        "file_too_large": (
            f"Give `{call}` a path on a filesystem that holds a file this size."
        ),
    }
    return fixes.get(reason, f"Give `{call}` a path in a folder this user can write.")


def _error_of(failure: _Failure, path: str, call: str) -> GoodfetchError:
    if failure.reason in _PATH_REASONS:
        return PathNotWritableError(
            f"The path `{path}` cannot be written ({failure.message}); "
            "nothing was written there.",
            fix=_path_fix(call, failure.reason),
            details={
                "reason": failure.reason,
                "os_code": failure.os_code,
                "path": path,
            },
        )
    return FileWriteFailedError(
        f"The file could not be written at `{path}` ({failure.message}); "
        "the path holds what it held before.",
        fix=f"Free space where `{path}` is, then call `{call}` again.",
        details={
            "reason": failure.reason,
            "os_code": failure.os_code,
            "path": path,
            "side": "program",
        },
    )


def _replaced_error_of(failure: _Failure, path: str, call: str) -> FileWriteFailedError:
    """Error for a folder-sync failure after rename already replaced `path` (ADR 0116).

    Always raises nonretryable `file_write_failed` with `side: "program"`,
    `replaced: True`, and `durability: "uncertain"`, bypassing `_PATH_REASONS`
    even on `EACCES`.
    """
    return FileWriteFailedError(
        f"The file replaced `{path}`, but synchronizing its folder failed "
        f"({failure.message}); survival of a power cut is not confirmed, and "
        "a later writer may have changed that path since.",
        fix=f"Inspect `{path}` or issue an explicit new `{call}` call.",
        details={
            "reason": failure.reason,
            "os_code": failure.os_code,
            "path": path,
            "side": "program",
            "replaced": True,
            "durability": "uncertain",
        },
    )


_UNSUPPORTED_DIR_SYNC_ERRNOS: frozenset[int] = frozenset(
    code
    for name in ("EINVAL", "ENOTSUP", "EOPNOTSUPP", "ENOSYS")
    if isinstance(code := getattr(errno, name, None), int)
)
"""POSIX errnos indicating directory `fsync(2)` is unsupported on this filesystem."""


def is_unsupported_dir_sync_errno(errnum: int | None) -> bool:
    """Whether `errnum` reports that directory `fsync(2)` is unsupported."""
    return errnum is not None and errnum in _UNSUPPORTED_DIR_SYNC_ERRNOS


def _raise(failure: _Failure, path: str, call: str) -> NoReturn:
    raise _error_of(failure, path, call) from failure.cause


def _folder_path_fix(call: str, reason: str) -> str:
    fixes = {
        "not_a_directory": (
            f"Give `{call}` a folder path whose target and parent folders are "
            "folders, not files or links."
        ),
        "invalid_filename": f"Give `{call}` a folder name this filesystem accepts.",
        "file_too_large": (
            f"Give `{call}` a path on a filesystem that holds a folder this size."
        ),
    }
    return fixes.get(
        reason, f"Give `{call}` a folder path in a parent folder this user can write."
    )


def _folder_error_of(failure: _Failure, path: str, call: str) -> GoodfetchError:
    if failure.reason in _PATH_REASONS:
        return PathNotWritableError(
            f"The path `{path}` cannot be written ({failure.message}); "
            "nothing was written there.",
            fix=_folder_path_fix(call, failure.reason),
            details={
                "reason": failure.reason,
                "os_code": failure.os_code,
                "path": path,
            },
        )
    return FileWriteFailedError(
        f"The folder could not be written at `{path}` ({failure.message}); "
        "the path holds what it held before.",
        fix=f"Free space where `{path}` is, then call `{call}` again.",
        details={
            "reason": failure.reason,
            "os_code": failure.os_code,
            "path": path,
            "side": "program",
        },
    )


def _folder_replaced_error_of(
    failure: _Failure, path: str, call: str
) -> FileWriteFailedError:
    return FileWriteFailedError(
        f"The folder replaced `{path}`, but synchronizing its parent folder failed "
        f"({failure.message}); survival of a power cut is not confirmed, and "
        "a later writer may have changed that path since.",
        fix=f"Inspect `{path}` or issue an explicit new `{call}` call.",
        details={
            "reason": failure.reason,
            "os_code": failure.os_code,
            "path": path,
            "side": "program",
            "replaced": True,
            "durability": "uncertain",
        },
    )


def _invalid_bundle_error(message: str, path: str, call: str) -> FileWriteFailedError:
    return FileWriteFailedError(
        f"The static folder bundle could not be read ({message}); "
        f"`{path}` holds what it held before.",
        fix=f"Check the engine's storage, then call `{call}` again.",
        details={
            "reason": "other",
            "os_code": None,
            "path": None,
            "side": "engine",
        },
    )


def _raise_folder(failure: _Failure, path: str, call: str) -> NoReturn:
    raise _folder_error_of(failure, path, call) from failure.cause


def _assert_folder_save_path(given: str, call: str) -> None:
    issue = _check_save_path(given)
    if issue is not None:
        _raise_folder(_Failure("invalid_filename", None, issue, None), given, call)


def _unix_code(name: str) -> str | None:
    """The OS's name for an error found before the OS reports one, where it has one."""
    return None if sys.platform == "win32" else name


def _set_hidden(path: Path, *, hidden: bool) -> None:
    """Sets or clears the hidden attribute on Windows, where a dot hides nothing."""
    if sys.platform != "win32":
        return
    import ctypes

    attribute = _FILE_ATTRIBUTE_HIDDEN if hidden else _FILE_ATTRIBUTE_NORMAL
    if not ctypes.windll.kernel32.SetFileAttributesW(str(path), attribute):
        raise ctypes.WinError()


def sync_folder(folder: Path) -> None:
    """Syncs `folder`, so the rename survives a crash, where a folder can be synced.

    Propagates directory-open failures and real `fsync` errors; ignores only
    documented unsupported-`fsync` errnos (`EINVAL`, `ENOTSUP`, `EOPNOTSUPP`,
    `ENOSYS`) on POSIX and is a documented no-op on Windows (ADR 0116).
    """
    if sys.platform == "win32":
        return
    descriptor = os.open(folder, os.O_RDONLY)
    try:
        os.fsync(descriptor)
    except OSError as error:
        if not is_unsupported_dir_sync_errno(error.errno):
            raise
    finally:
        os.close(descriptor)


def _remove(path: Path) -> None:
    try:
        path.unlink(missing_ok=True)
    except OSError:
        # Nothing more to do: the path itself was never touched.
        return


class FileSaving:
    """A file being written to its path under ADR 0116's rule, from parts.

    `write` each part, then `finish`, or `abort` to leave the path as it was.
    """

    def __init__(
        self, given: str, target: Path, partial: Path, file: BinaryIO, call: str
    ) -> None:
        """Takes the path as given, its absolute form, the temporary file, the call."""
        self._given = given
        self._target = target
        self._partial = partial
        self._file = file
        self._call = call
        self._closed = False
        self._installed = False

    @classmethod
    async def create(cls, path: str | os.PathLike[str], *, call: str) -> FileSaving:
        """Starts the file for `path`, relative to the working directory or absolute.

        Its missing folders are made, then its hidden temporary file created beside it.

        Raises:
            PathNotWritableError: The path cannot hold a file, such as a folder
                or a path through a file.
            FileWriteFailedError: Its storage failed.
        """
        given = os.fspath(path)
        return await anyio.to_thread.run_sync(cls._create, given, call)

    @classmethod
    def _create(cls, given: str, call: str) -> FileSaving:
        _assert_save_path(given, call)
        target = Path(given).absolute()
        if not target.name or given.endswith(("/", os.sep)):
            _raise(
                _Failure("invalid_filename", None, f"`{given}` names no file", None),
                given,
                call,
            )
        if target.is_dir():
            _raise(
                _Failure(
                    "is_a_directory",
                    _unix_code("EISDIR"),
                    f"`{given}` is a folder",
                    None,
                ),
                given,
                call,
            )
        folder = target.parent
        try:
            folder.mkdir(parents=True, exist_ok=True)
        except FileExistsError as error:
            _raise(
                _Failure(
                    "not_a_directory",
                    _unix_code("ENOTDIR"),
                    f"a file is where the folder `{folder}` should be",
                    error,
                ),
                given,
                call,
            )
        except OSError as error:
            _raise(_failure_of(error, "make its folder"), given, call)
        partial = folder / f".{target.name}.{secrets.token_hex(6)}.partial"
        try:
            file = partial.open("xb")
        except OSError as error:
            _raise(_failure_of(error, "create the temporary file"), given, call)
        saving = cls(given, target, partial, file, call)
        try:
            _set_hidden(partial, hidden=True)
        except OSError as error:
            saving._abort()
            _raise(_failure_of(error, "hide the temporary file"), given, call)
        return saving

    async def write(self, data: bytes) -> None:
        """Writes `data` after the bytes written before.

        Raises:
            FileWriteFailedError: The storage failed, such as when it is full;
                the temporary file is removed.
            PathNotWritableError: The file grew too large for its filesystem;
                the temporary file is removed.
        """
        try:
            await anyio.to_thread.run_sync(self._write, data)
        except BaseException:
            await self.abort()
            raise

    def _write(self, data: bytes) -> None:
        try:
            self._file.write(data)
            # Flushed per part, so a full storage fails this write, not the finish.
            self._file.flush()
        except OSError as error:
            _raise(_failure_of(error, "write the file"), self._given, self._call)

    async def write_base64(self, encoded: str) -> None:
        """Decodes `encoded` in bounded slices on a worker thread and writes them.

        Avoids blocking the event loop and avoids allocating a single full-size
        decoded buffer for multi-megabyte `$/chunk` payloads.

        Raises:
            FileWriteFailedError: The storage failed; the temporary file is removed.
            PathNotWritableError: The file grew too large; the temporary file is
                removed.
        """
        try:
            await anyio.to_thread.run_sync(self._write_base64, encoded)
        except BaseException:
            await self.abort()
            raise

    def _write_base64(self, encoded: str) -> None:
        try:
            for decoded in iter_decoded_base64_chunks(encoded):
                if decoded:
                    self._file.write(decoded)
            # Flushed per part, so a full storage fails this write, not the finish.
            self._file.flush()
        except OSError as error:
            _raise(_failure_of(error, "write the file"), self._given, self._call)

    async def finish(self) -> None:
        """Syncs the file, then renames it over the path and syncs its folder.

        Raises:
            FileWriteFailedError: Before replacement, leaving the path as it
                was; or after replacement with `replaced=True` and
                `durability="uncertain"` when folder synchronization fails.
            PathNotWritableError: Before replacement, as `write`.
        """
        try:
            await anyio.to_thread.run_sync(self._finish)
        except BaseException:
            if not self._installed:
                await self.abort()
            raise

    def _finish(self) -> None:
        doing = "sync the file"
        try:
            self._file.flush()
            os.fsync(self._file.fileno())
            doing = "close the file"
            self._closed = True
            self._file.close()
            doing = "show the file"
            _set_hidden(self._partial, hidden=False)
            doing = "rename it over the path"
            self._partial.replace(self._target)
        except OSError as error:
            _raise(_failure_of(error, doing), self._given, self._call)
        self._installed = True
        try:
            sync_folder(self._target.parent)
        except OSError as error:
            raise _replaced_error_of(
                _failure_of(error, "sync the folder"), self._given, self._call
            ) from error

    async def abort(self) -> None:
        """Removes the temporary file before replacement; no-op once installed."""
        if self._installed:
            return
        with anyio.CancelScope(shield=True):
            await anyio.to_thread.run_sync(self._abort)

    def _abort(self) -> None:
        if self._installed:
            return
        if not self._closed:
            self._closed = True
            try:
                self._file.close()
            except OSError:
                # Closing a file being removed: its bytes no longer matter.
                pass
        _remove(self._partial)


_FOLDER_BUNDLE_MAGIC = b"GFSE\x00\x01"
_MAX_ENTRY_PATH_BYTES = 4096


def _reject_non_directory_target(target: Path, given: str, call: str) -> bool:
    """Checks `lstat(target)` without following symlinks; returns if it exists."""
    try:
        info = os.lstat(target)
    except FileNotFoundError:
        return False
    except OSError as error:
        _raise_folder(_failure_of(error, "inspect the target folder"), given, call)
    if stat.S_ISLNK(info.st_mode):
        _raise_folder(
            _Failure(
                "not_a_directory",
                _unix_code("ENOTDIR"),
                f"`{given}` is a symbolic link, not a folder",
                None,
            ),
            given,
            call,
        )
    if not stat.S_ISDIR(info.st_mode):
        _raise_folder(
            _Failure(
                "not_a_directory",
                _unix_code("ENOTDIR"),
                f"`{given}` is a file, not a folder",
                None,
            ),
            given,
            call,
        )
    return True


class FolderSaving:
    """A folder being staged from a streamed `GFSE` framed bundle (ADR 0116).

    Files are written and synced inside a hidden sibling
    `.<name>.<random>.partial/` folder, then switched into place as a unit.
    """

    def __init__(self, given: str, target: Path, partial: Path, call: str) -> None:
        """Takes the path as given, its absolute target, staging folder, and call."""
        self._given = given
        self._target = target
        self._partial = partial
        self._call = call
        self._installed = False
        self._staged_dirs: set[Path] = set()
        self._stage = "magic"
        self._buf = bytearray()
        self._need = len(_FOLDER_BUNDLE_MAGIC)
        self._rel_path = ""
        self._entry_file: BinaryIO | None = None
        self._remaining = 0

    @classmethod
    async def create(cls, path: str | os.PathLike[str], *, call: str) -> FolderSaving:
        """Validates `path` and creates a hidden sibling staging folder beside it."""
        given = os.fspath(path)
        return await anyio.to_thread.run_sync(cls._create, given, call)

    @classmethod
    def _create(cls, given: str, call: str) -> FolderSaving:
        _assert_folder_save_path(given, call)
        target = Path(given).absolute()
        if not target.name or given.endswith(("/", os.sep)):
            _raise_folder(
                _Failure("invalid_filename", None, f"`{given}` names no folder", None),
                given,
                call,
            )
        _reject_non_directory_target(target, given, call)
        folder = target.parent
        try:
            folder.mkdir(parents=True, exist_ok=True)
        except FileExistsError as error:
            _raise_folder(
                _Failure(
                    "not_a_directory",
                    _unix_code("ENOTDIR"),
                    f"a file is where the parent folder `{folder}` should be",
                    error,
                ),
                given,
                call,
            )
        except OSError as error:
            _raise_folder(_failure_of(error, "make the parent folder"), given, call)
        partial = folder / f".{target.name}.{secrets.token_hex(6)}.partial"
        try:
            partial.mkdir()
        except OSError as error:
            _raise_folder(_failure_of(error, "create the staging folder"), given, call)
        saving = cls(given, target, partial, call)
        try:
            _set_hidden(partial, hidden=True)
        except OSError as error:
            saving._abort()
            _raise_folder(_failure_of(error, "hide the staging folder"), given, call)
        return saving

    async def write(self, data: bytes) -> None:
        """Consumes raw `GFSE` bundle bytes."""
        try:
            await anyio.to_thread.run_sync(self._feed, data)
        except BaseException:
            await self.abort()
            raise

    async def write_base64(self, encoded: str) -> None:
        """Decodes `encoded` in bounded slices and feeds the `GFSE` decoder."""
        try:
            await anyio.to_thread.run_sync(self._write_base64, encoded)
        except BaseException:
            await self.abort()
            raise

    def _write_base64(self, encoded: str) -> None:
        for decoded in iter_decoded_base64_chunks(encoded):
            if decoded:
                self._feed(decoded)

    def _feed(self, data: bytes) -> None:
        view = memoryview(data)
        offset = 0
        total = len(view)
        while offset < total:
            if self._stage == "body":
                take = min(self._remaining, total - offset)
                entry = self._entry_file
                if entry is None:
                    raise _invalid_bundle_error(
                        "missing staged file handle", self._given, self._call
                    )
                try:
                    entry.write(view[offset : offset + take])
                    entry.flush()
                except OSError as error:
                    _raise_folder(
                        _failure_of(error, "write a staged file"),
                        self._given,
                        self._call,
                    )
                offset += take
                self._remaining -= take
                if self._remaining == 0:
                    self._close_entry_file()
                    self._stage = "path_len"
                    self._buf.clear()
                    self._need = 4
            elif self._stage == "finished":
                raise _invalid_bundle_error(
                    "static export bundle has unexpected trailing bytes",
                    self._given,
                    self._call,
                )
            else:
                take = min(self._need - len(self._buf), total - offset)
                self._buf.extend(view[offset : offset + take])
                offset += take
                if len(self._buf) == self._need:
                    self._advance_header()

    def _advance_header(self) -> None:
        raw = bytes(self._buf)
        self._buf.clear()
        if self._stage == "magic":
            if raw != _FOLDER_BUNDLE_MAGIC:
                raise _invalid_bundle_error(
                    "static export bundle has invalid magic header",
                    self._given,
                    self._call,
                )
            self._stage = "path_len"
            self._need = 4
        elif self._stage == "path_len":
            (path_len,) = struct.unpack(">I", raw)
            if path_len == 0:
                self._stage = "finished"
                self._need = 0
            elif path_len > _MAX_ENTRY_PATH_BYTES:
                raise _invalid_bundle_error(
                    f"static export bundle entry path length {path_len} exceeds limit",
                    self._given,
                    self._call,
                )
            else:
                self._stage = "path"
                self._need = path_len
        elif self._stage == "path":
            try:
                rel_path = raw.decode("utf-8")
            except UnicodeDecodeError as error:
                raise _invalid_bundle_error(
                    "static export bundle entry path is not valid UTF-8",
                    self._given,
                    self._call,
                ) from error
            issue = _check_relative_path(rel_path)
            if issue is not None:
                _raise_folder(
                    _Failure(
                        "invalid_filename",
                        None,
                        f"`{rel_path}` is not a safe relative path: {issue}",
                        None,
                    ),
                    self._given,
                    self._call,
                )
            self._rel_path = rel_path
            self._stage = "body_len"
            self._need = 8
        elif self._stage == "body_len":
            (body_len,) = struct.unpack(">Q", raw)
            self._open_entry_file(self._rel_path)
            if body_len == 0:
                self._close_entry_file()
                self._stage = "path_len"
                self._need = 4
            else:
                self._stage = "body"
                self._remaining = body_len

    def _open_entry_file(self, rel_path: str) -> None:
        rel = Path(rel_path)
        parent = rel.parent
        if parent != Path():
            prefix = Path()
            for part in parent.parts:
                prefix = prefix / part
                self._staged_dirs.add(prefix)
            try:
                (self._partial / parent).mkdir(parents=True, exist_ok=True)
            except OSError as error:
                _raise_folder(
                    _failure_of(error, "create a staged subfolder"),
                    self._given,
                    self._call,
                )
        try:
            self._entry_file = (self._partial / rel).open("xb")
        except OSError as error:
            _raise_folder(
                _failure_of(error, "create a staged file"), self._given, self._call
            )

    def _close_entry_file(self) -> None:
        entry = self._entry_file
        self._entry_file = None
        if entry is None:
            return
        try:
            entry.flush()
            os.fsync(entry.fileno())
        except OSError as error:
            # Staged file sync already failed; the outer sync error is raised next.
            with contextlib.suppress(OSError):
                entry.close()
            _raise_folder(
                _failure_of(error, "sync a staged file"), self._given, self._call
            )
        try:
            entry.close()
        except OSError as error:
            _raise_folder(
                _failure_of(error, "close a staged file"), self._given, self._call
            )

    async def finish(self) -> None:
        """Verifies terminator, syncs staged folders, switches target, syncs parent."""
        try:
            await anyio.to_thread.run_sync(self._finish)
        except BaseException:
            if not self._installed:
                await self.abort()
            raise

    def _finish(self) -> None:
        if self._stage != "finished":
            raise _invalid_bundle_error(
                "static export bundle ended before its terminator",
                self._given,
                self._call,
            )
        try:
            for rel_dir in sorted(
                self._staged_dirs, key=lambda p: len(p.parts), reverse=True
            ):
                sync_folder(self._partial / rel_dir)
            sync_folder(self._partial)
            _set_hidden(self._partial, hidden=False)
        except OSError as error:
            _raise_folder(
                _failure_of(error, "sync the staging folder"),
                self._given,
                self._call,
            )
        target_exists = _reject_non_directory_target(
            self._target, self._given, self._call
        )
        self._switch_into_place(target_exists)
        try:
            sync_folder(self._target.parent)
        except OSError as error:
            raise _folder_replaced_error_of(
                _failure_of(error, "sync the parent folder"),
                self._given,
                self._call,
            ) from error

    def _switch_into_place(self, target_exists: bool) -> None:
        if not target_exists:
            try:
                os.rename(self._partial, self._target)
                self._installed = True
                return
            except OSError as error:
                if error.errno not in {errno.ENOTEMPTY, errno.EEXIST}:
                    _raise_folder(
                        _failure_of(error, "switch the staged folder into place"),
                        self._given,
                        self._call,
                    )
                _reject_non_directory_target(self._target, self._given, self._call)

        old_path = self._partial.with_name(f"{self._partial.name}.old")
        moved_old = False
        try:
            os.rename(self._target, old_path)
            moved_old = True
        except FileNotFoundError:
            moved_old = False
        except OSError as error:
            _raise_folder(
                _failure_of(error, "move the previous folder aside"),
                self._given,
                self._call,
            )
        try:
            os.rename(self._partial, self._target)
        except OSError as error:
            if moved_old:
                # Best-effort rollback on switch failure; switch error is raised next.
                with contextlib.suppress(OSError):
                    os.rename(old_path, self._target)
            _raise_folder(
                _failure_of(error, "switch the staged folder into place"),
                self._given,
                self._call,
            )
        # Publication succeeded: disarm cleanup immediately before removing old copy.
        self._installed = True
        if moved_old:
            shutil.rmtree(old_path, ignore_errors=True)

    async def abort(self) -> None:
        """Removes the staging folder before switch; no-op once installed."""
        if self._installed:
            return
        with anyio.CancelScope(shield=True):
            await anyio.to_thread.run_sync(self._abort)

    def _abort(self) -> None:
        if self._installed:
            return
        entry = self._entry_file
        self._entry_file = None
        if entry is not None:
            # Closing a staged file being removed on abort; its bytes no longer matter.
            with contextlib.suppress(OSError):
                entry.close()
        shutil.rmtree(self._partial, ignore_errors=True)


class _SaveSink(Protocol):
    async def write_base64(self, encoded: str) -> None: ...
    async def finish(self) -> None: ...
    async def abort(self) -> None: ...


async def write_file_whole(
    path: str | os.PathLike[str],
    content: bytes | AsyncIterable[bytes],
    *,
    call: str,
) -> None:
    """Writes `content` at `path` whole or not at all (ADR 0116).

    A relative path resolves against the working directory, missing folders
    are made and a file there is replaced. A cancellation, such as a
    deadline's, leaves the path as it was. `call` is the call whose path it
    was, such as `save_as`, which the errors' `fix` names.

    Raises:
        PathNotWritableError: The path caused the failure.
        FileWriteFailedError: The storage did, with side `program`.
    """
    saving = await FileSaving.create(path, call=call)
    try:
        if isinstance(content, bytes):
            await saving.write(content)
        else:
            async for part in content:
                await saving.write(part)
    except BaseException:
        await saving.abort()
        raise
    await saving.finish()


def _sole(failures: BaseExceptionGroup[BaseException]) -> BaseException:
    """The one failure in `failures` once flattened, or the group if it has several."""
    leaves: list[BaseException] = []
    pending: list[BaseException] = [failures]
    while pending:
        failure = pending.pop()
        if isinstance(failure, BaseExceptionGroup):
            group = cast("BaseExceptionGroup[BaseException]", failure)
            pending.extend(group.exceptions)
        else:
            leaves.append(failure)
    return leaves[0] if len(leaves) == 1 else failures


def iter_decoded_base64_chunks(
    data: str, *, slice_chars: int = BASE64_DECODE_SLICE_CHARS
) -> Iterator[bytes]:
    """Yields decoded binary slices of `data` without materializing the whole payload.

    `slice_chars` is rounded down to a positive multiple of 4 so standard
    base64 payloads decode in-place without carry copies; inputs with embedded
    whitespace or non-base64 separators fall back to a bounded 0..3-char carry
    buffer matching `base64.b64decode` semantics.
    """
    if not data:
        return
    step = max(4, (slice_chars // 4) * 4)
    total = len(data)
    carry = ""
    offset = 0
    while offset < total:
        part = data[offset : offset + step]
        offset += step
        if not carry and len(part) % 4 == 0:
            try:
                decoded = binascii.a2b_base64(part, strict_mode=True)
            except binascii.Error:
                decoded = None
            if decoded is not None:
                yield decoded
                continue
        cleaned = carry + _NON_BASE64.sub("", part)
        aligned = (len(cleaned) // 4) * 4
        if aligned:
            yield binascii.a2b_base64(cleaned[:aligned])
        carry = cleaned[aligned:]
    if carry:
        yield binascii.a2b_base64(carry)


def _chunk_data(params: object) -> str | None:
    """One `$/chunk` notification's base64 payload, or `None` when absent."""
    members = object_members(params)
    data = None if members is None else members.get("data")
    return data if isinstance(data, str) else None


async def save_file(
    connection: ClientConnection,
    method: str,
    params: Mapping[str, object],
    path: str | os.PathLike[str],
    *,
    call: str,
) -> object:
    """Makes `method`, a save call such as `download.save_as`, leaving a file at `path`.

    The file lands whole or not at all (ADR 0116), whoever writes it. For an
    Attached engine, the call carries the path, made absolute against the
    working directory, and the engine may write it; a Daemon (local or
    remote), or an engine that answers `written: False`, streams the bytes in
    `$/chunk` notifications, `CHUNKS_AHEAD` credits ahead, and this decodes
    and writes them through a bounded buffer. A failure or a cancellation
    before replacement leaves the path as it was; if folder synchronization
    fails after replacement, raises nonretryable `file_write_failed` with
    `replaced=True` and `durability="uncertain"`.

    Returns:
        The call's result, as the engine sent it, which carries `written`.

    Raises:
        PathNotWritableError: From the engine's write or this one's.
        FileWriteFailedError: From the engine's write or this one's.
        EngineOutputInvalidError: The engine sent more chunks than credited.
    """
    given = os.fspath(path)
    _assert_save_path(given, call)
    return await _save_stream(
        connection,
        method,
        params,
        given,
        call=call,
        create_sink=lambda: FileSaving.create(path, call=call),
    )


async def save_folder(
    connection: ClientConnection,
    method: str,
    params: Mapping[str, object],
    path: str | os.PathLike[str],
    *,
    call: str,
) -> object:
    """Makes `method`, a static-folder save call such as `static_export.save_as`.

    Places the complete folder at `path` whole or not at all (ADR 0116): an
    Attached engine switches `path` directly; a Daemon streams a `GFSE` framed
    bundle in `$/chunk` notifications under `$/credit` for `FolderSaving` to
    unpack and switch atomically.
    """
    given = os.fspath(path)
    _assert_folder_save_path(given, call)
    return await _save_stream(
        connection,
        method,
        params,
        given,
        call=call,
        create_sink=lambda: FolderSaving.create(path, call=call),
    )


async def _save_stream(
    connection: ClientConnection,
    method: str,
    params: Mapping[str, object],
    given: str,
    *,
    call: str,
    create_sink: Callable[[], Awaitable[_SaveSink]],
) -> object:
    local = connection.engine.kind == "attached"
    sent_params: dict[str, object] = dict(params)
    if local:
        sent_params["path"] = str(await anyio.Path(given).absolute())
    # Bounded by CHUNKS_AHEAD credits: never buffer unbounded chunks in memory.
    send, receive = anyio.create_memory_object_stream[str](max_buffer_size=CHUNKS_AHEAD)
    call_id: list[int] = []
    call_sent = anyio.Event()
    saving: _SaveSink | None = None
    overflow_error: EngineOutputInvalidError | None = None

    def notified(notification: str, chunk: object) -> None:
        nonlocal overflow_error
        if notification != "$/chunk" or overflow_error is not None:
            return
        encoded = _chunk_data(chunk)
        if encoded is None:
            return
        try:
            send.send_nowait(encoded)
        except anyio.WouldBlock:
            overflow_error = EngineOutputInvalidError(
                f"the engine sent more than {CHUNKS_AHEAD} uncredited `$/chunk` "
                f"notifications during `{call}`",
                fix="Update the engine so it honours `$/credit` flow control.",
            )
            send.close()
        except (anyio.ClosedResourceError, anyio.BrokenResourceError):
            return

    def sent(message_id: int) -> None:
        call_id.append(message_id)
        call_sent.set()

    async def grant(credits: int) -> None:
        await call_sent.wait()
        await connection.notify("$/credit", {"id": call_id[0], "credits": credits})

    async def write_chunks() -> None:
        nonlocal saving
        await grant(CHUNKS_AHEAD)
        async with receive:
            async for encoded in receive:
                if overflow_error is not None:
                    raise overflow_error
                saving = saving or await create_sink()
                await saving.write_base64(encoded)
                await grant(1)
        if overflow_error is not None:
            raise overflow_error

    async def make_call() -> object:
        async with send:
            return await connection.stream(method, sent_params, notified, sent=sent)

    result: object = None
    try:
        failed: BaseException | None = None
        try:
            async with anyio.create_task_group() as group:
                group.start_soon(write_chunks)
                result = await make_call()
        except BaseExceptionGroup as failures:
            # One failure ends the call and the writing both: it is raised as it was,
            # its own cause kept.
            failed = _sole(failures)
        if failed is not None:
            raise failed
        members = object_members(result) or {}
        if members.get("written") is True:
            if saving is not None:
                await saving.abort()
            return result
        saving = saving or await create_sink()
    except BaseException:
        if saving is not None:
            await saving.abort()
        raise
    await saving.finish()
    return result
