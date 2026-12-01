import { useQuery } from "@tanstack/react-query";
import type { TranscriptMessageAuthor } from "@lightspeed-ai/sdk";
import { api } from "@/api";
import { useActiveUniverse } from "@/lib/universes";

/// A named actor in a universe: a person, or a service user acting through
/// its API key. The server names only actors with a role there.
export interface UniversePerson {
  id: string;
  name: string;
  kind: "user" | "serviceUser";
}

/// The server's cap on one lookup.
export const PEOPLE_LOOKUP_LIMIT = 100;

type Waiter = { resolve: (person: UniversePerson | null) => void; reject: (error: unknown) => void };
const batches = new Map<string, Map<string, Waiter[]>>();

/// Looks up one actor's name. Lookups made in the same tick for one universe
/// share requests of up to 100 IDs, so a transcript's authors cost one round
/// trip. An actor the server leaves out resolves to null.
export function lookupPerson(universeId: string, id: string): Promise<UniversePerson | null> {
  return new Promise((resolve, reject) => {
    let batch = batches.get(universeId);
    if (!batch) {
      batch = new Map();
      batches.set(universeId, batch);
      setTimeout(() => flush(universeId), 0);
    }
    const waiters = batch.get(id) ?? [];
    waiters.push({ resolve, reject });
    batch.set(id, waiters);
  });
}

function flush(universeId: string) {
  const batch = batches.get(universeId);
  batches.delete(universeId);
  if (!batch) return;
  const ids = [...batch.keys()];
  for (let start = 0; start < ids.length; start += PEOPLE_LOOKUP_LIMIT) {
    const chunk = ids.slice(start, start + PEOPLE_LOOKUP_LIMIT);
    const query = new URLSearchParams({ ids: chunk.join(",") });
    api<{ people: UniversePerson[] }>("GET", `/api/ui/universes/${encodeURIComponent(universeId)}/people?${query}`).then(
      ({ people }) => {
        const found = new Map(people.map((person) => [person.id, person]));
        for (const id of chunk) for (const waiter of batch.get(id)!) waiter.resolve(found.get(id) ?? null);
      },
      (error: unknown) => {
        for (const id of chunk) for (const waiter of batch.get(id)!) waiter.reject(error);
      },
    );
  }
}

/// The display name of a message's author in the universe on screen, or
/// undefined while it loads or when the server does not name them.
export function useAuthorName(author: TranscriptMessageAuthor | undefined): string | undefined {
  const universeId = useActiveUniverse().universe?.id;
  const id = author?.kind === "actor" ? author.id : undefined;
  const person = useQuery({
    queryKey: ["universe-people", universeId, id],
    queryFn: () => lookupPerson(universeId!, id!),
    enabled: universeId !== undefined && id !== undefined,
    staleTime: 10 * 60_000,
    retry: false,
  });
  return person.data?.name;
}
