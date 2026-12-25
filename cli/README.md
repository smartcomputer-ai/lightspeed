# Lightspeed CLI

The command line and terminal chat for the Lightspeed runtime.
[Command line](../docs/using-lightspeed/cli.md) explains how to use it. This page
is for people who change it.

## Try it

Start a runtime with `./dev.sh`, then build and open the chat from the root of the
repository. A model key in `.env` gives the development universe a default model.

```bash
npm ci
npm run build --workspace @lightspeed-ai/cli
node cli/dist/lightspeed.js connect dev
node cli/dist/lightspeed.js chat
```

Type `/help` in the chat for commands and keys. To use it in a script, pass a
message. The reply goes to standard output, everything else to standard error:

```bash
node cli/dist/lightspeed.js chat "Summarize the release notes"
```

It exits with 0 when the run completes, 1 when it fails and 3 when it waits for
a person to respond.

## How it is built

- `src/program.ts` puts the commands together. Another package can add its own to
  what `buildProgram` returns.
- `src/connection.ts` resolves the server, credential and universe.
- `src/commands/` has one file for each command group.
- `src/files/` turns a directory into a snapshot and back. A snapshot is named by
  the hash of its manifest, so `manifest.ts` has to encode it exactly as the
  runtime does.
- `src/chat/session.ts` is an open session without any drawing: its transcript,
  kept current by the SDK's live stream, and what a person can do in it.
- `src/chat/ui/` draws it with [pi-tui](https://github.com/earendil-works/pi/tree/main/packages/tui).
- `sdks/transcript` turns session events into the transcript.

The chat writes into the terminal's own scrollback, so scrolling, searching and
copying work as usual. Lines that have scrolled off the screen can't be changed
without wiping the scrollback. `src/chat/ui/transcript-view.ts` therefore leaves
them as they are until something redraws everything, such as a resize.

Text from a server or a model goes through `clean` in `src/chat/ui/text.ts` or
`escapeControls` in `src/output.ts` before it reaches the terminal.

## Test

```bash
npm run test --workspace @lightspeed-ai/cli
npm run typecheck --workspace @lightspeed-ai/cli
```

The chat tests run the real interface against a small HTTP runtime and read the
result from a terminal emulator, scrollback included.

## Update the picture of the chat

`docs/images/chat.svg` shows a real chat. Record one in a terminal with 88 columns
and 32 rows, and draw what it shows at the end:

```bash
script -q chat.raw node cli/dist/lightspeed.js chat --upload docs/how-it-works
node cli/scripts/terminal-image.mjs chat.raw docs/images/chat.svg 88 32
```

Leave the chat by closing the terminal window, because `/quit` changes the last
screen.
