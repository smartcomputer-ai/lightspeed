import { settings, type Setting } from "@/lib/settings";

/// Whether a list opened bare reopens the item open last. Phones show the
/// list first: list and detail share the screen only from the `md`
/// breakpoint (768px, the one `useIsMobile` uses). Read at once, not from
/// `useIsMobile`, whose first render always reports a wide screen.
export function reopensLastOpened(): boolean {
  return window.innerWidth >= 768;
}

/// Remembers the item open now.
export function rememberOpened(setting: Setting<string | null>, id: string) {
  if (settings.get(setting) === id) return;
  settings.set(setting, id).catch(() => {
    // The list opens bare instead.
  });
}

/// Forgets an item that is gone, unless something else was opened since.
export function forgetOpened(setting: Setting<string | null>, id: string) {
  if (settings.get(setting) !== id) return;
  settings.set(setting, null).catch(() => {
    // A stale item is dropped again when it is next found missing.
  });
}
