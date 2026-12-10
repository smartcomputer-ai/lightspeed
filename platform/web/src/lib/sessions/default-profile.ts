import { useMutation, useQueryClient } from "@tanstack/react-query";
import { api, type Universe } from "@/api";
import { SETTINGS, useSetting } from "@/lib/settings";
import type { PersonalProfileDefault } from "@/lib/settings/registry";
import { useActionPermissions } from "@/lib/permissions";

/// The profile new sessions start from in the web UI. A universe Admin may
/// choose one for everyone (kept by the Platform on the universe), and each
/// member may choose their own over it (a setting of theirs). The runtime
/// knows of neither: sessions created through the API start from what they
/// name.

/// Where the default a dialog starts from comes from.
export type DefaultProfileSource = "personal" | "universe" | "none";

export interface ResolvedDefaultProfile {
  /// The profile to preselect; null starts without one.
  profileId: string | null;
  source: DefaultProfileSource;
}

/// The member's own choice wins over the universe's. A profile that no longer
/// exists (deleted since it was chosen) is skipped: the member's then falls
/// back to the universe's, and the universe's to none. `known` is the
/// universe's profile ids, or undefined while they load (nothing is skipped
/// then).
export function resolveDefaultProfile(
  universeDefault: string | null | undefined,
  personal: PersonalProfileDefault | null,
  known: readonly string[] | undefined,
): ResolvedDefaultProfile {
  const exists = (id: string) => !known || known.includes(id);
  if (personal && (personal.profileId === null || exists(personal.profileId))) {
    return { profileId: personal.profileId, source: "personal" };
  }
  if (universeDefault && exists(universeDefault)) return { profileId: universeDefault, source: "universe" };
  return { profileId: null, source: "none" };
}

/// The personal setting that makes `profileId` (null: no profile) the
/// member's default. Choosing what the universe already defaults to clears
/// the member's own choice, so they follow the universe when it changes.
export function personalDefaultFor(
  profileId: string | null,
  universeDefault: string | null | undefined,
): PersonalProfileDefault | null {
  return profileId === (universeDefault ?? null) ? null : { profileId };
}

/// The universe's and the member's default profile for new sessions, with
/// setters. Setting the universe's needs the administer permission.
export function useDefaultSessionProfile(universe: Universe | undefined) {
  const universeId = universe?.id ?? "";
  const universeDefault = universe?.defaultProfileId ?? null;
  const [personal, setPersonal] = useSetting(SETTINGS.defaultSessionProfile(universeId));
  const canSetUniverseDefault = useActionPermissions(universe?.id).can("administer");
  const queryClient = useQueryClient();
  const saveUniverseDefault = useMutation({
    mutationFn: (defaultProfileId: string | null) =>
      api<Universe>("PATCH", `/api/ui/universes/${universeId}`, { defaultProfileId }),
    onSuccess: (updated) => {
      queryClient.setQueryData<Universe[]>(["universes"], (rows) => rows?.map((row) => (row.id === updated.id ? updated : row)));
      void queryClient.invalidateQueries({ queryKey: ["universes"] });
    },
  });
  return {
    universeDefault,
    personal,
    /// Makes this profile (null: no profile) the member's own default.
    setPersonalDefault: (profileId: string | null) => setPersonal(personalDefaultFor(profileId, universeDefault)),
    /// Drops the member's own choice: they follow the universe's again.
    clearPersonalDefault: () => setPersonal(null),
    canSetUniverseDefault,
    saveUniverseDefault,
  };
}
