"""Content-addressed multipart upload from a seekable local file."""

from __future__ import annotations

import asyncio
import hashlib
import os
from collections.abc import AsyncIterator
from typing import TYPE_CHECKING, BinaryIO

from ._options import HeadersInput
from .errors import LightspeedApiError, LightspeedTransportError
from .types import BlobPutResult

if TYPE_CHECKING:
    from .client import AsyncLightspeedClient

_READ_BYTES = 1024 * 1024


def _hash_file(file: BinaryIO, size: int, part_bytes: int) -> tuple[str, list[str]]:
    whole = hashlib.sha256()
    parts = []
    for start in range(0, size, part_bytes):
        part = hashlib.sha256()
        remaining = min(part_bytes, size - start)
        while remaining:
            chunk = file.read(min(remaining, _READ_BYTES))
            if not chunk:
                raise ValueError("File changed while hashing")
            whole.update(chunk)
            if size > part_bytes:
                part.update(chunk)
            remaining -= len(chunk)
        if size > part_bytes:
            parts.append("sha256:" + part.hexdigest())
    if file.read(1):
        raise ValueError("File changed while hashing")
    target = "sha256:" + whole.hexdigest()
    return target, parts or [target]


async def _read_part(file: BinaryIO, start: int, size: int) -> AsyncIterator[bytes]:
    await asyncio.to_thread(file.seek, start)
    while size:
        chunk = await asyncio.to_thread(file.read, min(_READ_BYTES, size))
        if not chunk:
            raise ValueError("File changed during upload")
        size -= len(chunk)
        yield chunk


def _checked_receipt(result: BlobPutResult, ref: str, size: int) -> BlobPutResult:
    if result.get("blobRef") != ref or result.get("bytes") != size:
        raise LightspeedTransportError("Blob receipt does not match the uploaded content")
    return result


async def upload_file(
    client: AsyncLightspeedClient, path: str | os.PathLike[str], part_bytes: int, headers: HeadersInput | None,
) -> BlobPutResult:
    with open(path, "rb") as file:
        size = os.fstat(file.fileno()).st_size
        if part_bytes < 1 or size > 1024**4 or (size + part_bytes - 1) // part_bytes > 10_000:
            raise ValueError("Invalid file or part size for blob composition")
        target, parts = await asyncio.to_thread(_hash_file, file, size, part_bytes)
        refs = list(dict.fromkeys([target, *parts]))
        stored: set[str] = set()
        # Presence uses query parameters. Keep each URL below common ingress limits.
        for start in range(0, len(refs), 64):
            response = await client.has_blobs(blob_refs=refs[start:start + 64], headers=headers)
            stored.update(item["blobRef"] for item in response.get("blobs", []) if item["exists"])
            if target in stored:
                result = await client.compose_blob(target, parts=[target], size_bytes=size, headers=headers)
                return _checked_receipt(result, target, size)
        for index, ref in enumerate(parts):
            if ref in stored:
                continue
            start = index * part_bytes
            length = min(part_bytes, size - start)
            for attempt in range(3):
                try:
                    result = await client.upload_blob(
                        ref, _read_part(file, start, length), content_length=length, headers=headers,
                    )
                    _checked_receipt(result, ref, length)
                    break
                except (LightspeedApiError, LightspeedTransportError) as error:
                    transient = error.transient if isinstance(error, LightspeedTransportError) else (
                        error.status >= 500 or error.status in (408, 429)
                    )
                    if not transient or attempt == 2:
                        raise
                    await asyncio.sleep(0.25 * 2**attempt)
            stored.add(ref)
        if len(parts) == 1:
            return {"blobRef": target, "bytes": size}
        result = await client.compose_blob(target, parts=parts, size_bytes=size, headers=headers)
        return _checked_receipt(result, target, size)
