# Transfer between VFS and an environment

Workspace files and machine files are separate. An agent copies them with two
tools: `vfs_materialize` puts workspace files onto the active machine, and
`vfs_capture` saves files of the machine into a workspace. The copies stay
independent afterwards.

For example, an agent copies a skill to the machine, runs it, and saves the
output:

```text
vfs_materialize(
  source_vfs_path = "/workspace/skills/review",
  destination_environment_path = "./skills/review"
)

vfs_capture(
  source_environment_path = "./output",
  destination_vfs_path = "/workspace/results"
)
```

The destination is exact. The contents of `./output` land directly in
`/workspace/results`, not in a folder `output` below it. Binary files, empty
directories and, on Linux and macOS, the executable flag are kept.

## What the session needs

The session needs an attached workspace and an active environment, with enough
access to both. It does not need permission to run commands.

| Tool | Access to the workspace | Access to the environment |
| --- | --- | --- |
| `vfs_materialize` | `read` | `edit` |
| `vfs_capture` | `edit` | `read` |

A snapshot is always read-only, so it can only be a source. The agent gets the
tools when the attachments of the session allow them. This configuration allows
both directions:

```json
{
  "features": {
    "vfs": {
      "workspaces": [
        { "workspaceId": "release-notes", "path": "/workspace", "access": "edit" }
      ]
    },
    "environments": {
      "environments": [
        { "environmentId": "build-machine", "access": "exec", "default": true }
      ]
    }
  }
}
```

Each path must lie within one attachment. A transfer cannot copy a directory that
spans several.

## What happens to the destination

By default, a transfer replaces the destination completely. When it replaces a
directory, files that exist only there are removed. Everything beside the
destination stays. With `on_existing = "error"`, the transfer fails instead if
the destination exists. A destination that is itself a symbolic link or a
special file is refused.

The new content appears in one step. A failed transfer leaves the old
destination as it was, but may leave new parent directories behind. There is no
merging, and no synchronization afterwards.

**If someone changed the workspace during a capture**, the capture does not
overwrite the change. The result says `published: false` and names a snapshot
with the captured files below `/selection`. The agent can take the files from
there.

On Windows, a directory can be materialized only to a destination that does not
exist yet.

## What a capture includes

A capture copies the whole tree, with hidden files and files that `.gitignore`
excludes. It never includes:

- version-control folders (`.git`, `.hg`, `.svn` and `.jj`);
- the daemon's state directory and registration key file;
- on Linux, the `/proc` and `/sys` file systems.

It stores the target of a symbolic link if the target is inside the tree. The
capture fails on a link that leaves the tree, a cycle of links, or a special file
such as a device. It skips names that are not UTF-8 and reports how many.

A capture reads a live file system. It fails if it notices a change, but it is not
a snapshot of the disk. Stop programs that write to the files if the files must
fit together.

## Large files

Transfers compare checksums and send only what the other side does not have, so
repeating a copy is cheap. Large files move in chunks. The machine needs space
for the existing tree and the new one at the same time.

All paths must lie inside the daemon's filesystem root. The
[transfer protocol](../reference/environment-protocol.md#files-and-transfers)
describes the limits, and how to write a client of your own.
