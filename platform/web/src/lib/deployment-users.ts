import { useQuery } from "@tanstack/react-query";
import { api } from "@/api";

/// Someone an organization's member managers may add.
export interface MemberCandidate {
  id: string;
  name: string;
  email: string;
}

/// Everyone active on the deployment who is not yet a member of the
/// organization, sorted by name. The server refuses personal organizations.
export function useMemberCandidates(organizationId: string) {
  return useQuery({
    queryKey: ["organization-member-candidates", organizationId],
    queryFn: async () =>
      (await api<{ users: MemberCandidate[] }>("GET", `/api/ui/organizations/${encodeURIComponent(organizationId)}/member-candidates`)).users,
  });
}
