# Move single files

An agent can hand over a file of its machine, and put a file that somebody sent onto the
machine. Both work with binary files and with files of any size, and the content never
passes through the conversation.

| The agent wants to | Tool |
| --- | --- |
| Refer to a file of the machine | `file_reference` |
| Write content from a reference to a file | The tool that writes files, `write_file` or `Write`, with `content_ref` |

To keep a whole folder the same as a workspace, [connect the
workspace](connected-workspaces.md) instead.

## Get a file from the machine

Ask for a link in the answer:

```text
Create the report as report.pdf. Use file_reference for that file, then include the
returned link in your final answer.
```

The answer contains a link such as `[Report](file:HANDLE)`. A client offers the file for
download, and shows an image for `![Chart](file:HANDLE)`. A program finds it in the
`attachments` of the tool call and gets the content with `blobs/read`.

The link belongs to the file as it was at that moment. It stays valid if the file is
changed or deleted, or if the machine is closed.

A folder cannot be referred to. The agent can pack it into one file first, for example
with `tar`.

## Put a file on the machine

Images and PDF files that you attach to a message have a handle that the agent can use:

```text
Save the attached PDF as input.pdf on the machine, and run ./extract.sh with it.
```

The agent calls its write tool with the handle in `content_ref`. The same works for a file
that a tool returned, such as a download or the result of an MCP server.

**From one agent to another**, a file goes the same way: a sub-agent links it in its final
answer, and the agent that called it writes it to its own machine. See [Return file
attachments](../using-lightspeed/subagents-and-federation.md#return-file-attachments).

## What the session needs

A machine. `file_reference` needs the access level `read`, and writing needs
`edit`. Neither needs permission to run commands.

Without one, both tools work on the files of the [attached
workspaces](../using-lightspeed/workspaces-and-skills.md#share-an-immutable-file-in-an-answer).

## Large files

- **Only what is missing is sent.** The machine and Lightspeed compare checksums first, so
  repeating a call is cheap.
- **Large files go in parts.** If the connection breaks while a file is written, the
  next attempt goes on where this one stopped, unless the daemon was restarted.
- **The file appears once it is complete.** Until then, the old one stays as it is. The
  machine needs space for the new file twice: in the daemon's state directory and
  at its destination.
- **A file that a program writes to all the time** cannot be referred to, because no
  version of it stays long enough to be read. Copy it first.

All paths must lie inside the daemon's filesystem root. The [environment
protocol](../reference/environment-protocol.md#files) describes the requests.
