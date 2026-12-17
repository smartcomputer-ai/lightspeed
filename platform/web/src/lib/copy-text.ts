/// Copies text, falling back to a hidden textarea where the async clipboard
/// API is unavailable (plain-HTTP origins other than localhost). Rejects when
/// neither way copied it.
export async function copyText(text: string): Promise<void> {
  try {
    await navigator.clipboard.writeText(text);
    return;
  } catch {
    // Selecting the textarea takes the focus; it goes back where it was.
    const focused = document.activeElement;
    const area = document.createElement("textarea");
    area.value = text;
    area.setAttribute("readonly", "");
    area.style.position = "fixed";
    area.style.opacity = "0";
    document.body.append(area);
    area.select();
    const copied = document.execCommand("copy");
    area.remove();
    if (focused instanceof HTMLElement) focused.focus({ preventScroll: true });
    if (!copied) throw new Error("Copy failed");
  }
}
