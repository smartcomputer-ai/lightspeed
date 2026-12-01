import { useQuery } from "@tanstack/react-query";
import { useMatch } from "react-router-dom";
import { FEATURES, type FeatureKey, type FeatureStates } from "@lightspeed-ai/platform-shared";
import { api, type Universe } from "@/api";
import { SETTINGS, settings } from "@/lib/settings";

/// The server returns effective access, including inherited organization and
/// platform administration. Working navigation filters this list with
/// `memberships`; a universe outside it still opens by its address.
export function useUniverses() {
  return useQuery({
    queryKey: ["universes"],
    queryFn: () => api<Universe[]>("GET", "/api/ui/universes"),
    refetchInterval: 30000,
  });
}

/// The active universes the caller belongs to itself. Universes reached only
/// through platform administration stay out of the switcher and the landing
/// page; they open from the admin area or by their address.
export function memberships(universes: Universe[] | undefined): Universe[] {
  return (universes ?? []).filter((u) => u.role != null && u.status === "active" && u.direct !== false);
}

/// Resolves the working or administrative universe route against the same
/// authorized inventory.
export function useActiveUniverse(): {
  universe: Universe | undefined;
  handle: string | undefined;
  isLoading: boolean;
} {
  const work = useMatch("/u/:handle/*");
  const admin = useMatch("/admin/organizations/:organizationId/universes/:handle/*");
  const handle = work?.params.handle ?? admin?.params.handle;
  const universes = useUniverses();
  return {
    universe: handle ? universes.data?.find((u) => u.status !== "deleting" && u.handle === handle && (!admin || u.organizationId === admin.params.organizationId)) : undefined,
    handle,
    isLoading: universes.isLoading,
  };
}

/// Landing page inside a universe: its bots while that feature is on, its
/// sessions otherwise.
export function universeHome(universe: { handle: string; features?: FeatureStates }): string {
  return `/u/${universe.handle}/${universe.features?.bots ? "bots" : "sessions"}`;
}

/// Whether a feature is on in the active universe. Use the default while
/// the universe loads or when the server omits this switch.
export function useFeature(feature: FeatureKey): boolean {
  const { universe } = useActiveUniverse();
  return universe?.features?.[feature] ?? FEATURES[feature].default;
}

export function rememberUniverse(handle: string) {
  settings.set(SETTINGS.lastUniverse, handle).catch(() => {
    // The landing page falls back to the first universe.
  });
}

export function lastUniverse(): string | null {
  return settings.get(SETTINGS.lastUniverse);
}
