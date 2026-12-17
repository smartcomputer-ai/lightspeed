# Whisperink components

Components taken over from the Whisperink UI kit into the web UI kit
(`platform/web/src/components/ui`). They have been added, with examples and
documentation in the UI overview (`/debug/ui-overview`, development builds
only), but **they are not yet integrated**: no screen of the product uses them.

| Component | What it is | Source | UI overview |
| --- | --- | --- | --- |
| Page manual and guided tour (`HelpMenu`, `helpTarget`) | Inline help topics on a screen's features, read together as a manual or one by one as a tour | `help-menu.tsx`, `help-target.ts`, `help-tour.tsx` | Help & documentation (`/help`) |
| Confirm dialog (`ConfirmDialog`) | The question before an action; shows progress while it runs, and the reason when it fails | `confirm-dialog.tsx` | Confirm & error dialogs (`/confirm-error`) |
| Error dialog (`ErrorDialog`) | What failed and why, the causes, and the full report behind a toggle | `error-dialog.tsx` | Confirm & error dialogs (`/confirm-error`) |
| Number field (`NumberInput`) | A number that can be typed freely or stepped, with a range, whole or blank | `number-input.tsx` | Number inputs (`/numbers`) |
| Code block and inline code (`CodeBlock`, `InlineCode`) | Code, configuration or output with a copy button, and code in running text | `code-block.tsx` | Code (`/code`) |
