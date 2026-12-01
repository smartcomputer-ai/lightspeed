import { useQuery } from "@tanstack/react-query";
import { api } from "@/api";
import { authClient, type SessionUser } from "@/auth";

export interface DeploymentUser extends SessionUser {
  createdAt?: string | Date;
}

/// Everyone who can sign in to the deployment, for those who manage users.
export function useDeploymentUsers(enabled = true) {
  return useQuery({
    queryKey: ["admin", "users"],
    enabled,
    queryFn: async () => {
      const result = await authClient.admin.listUsers({ query: { limit: 200, sortBy: "createdAt" } });
      if (result.error) throw new Error(result.error.message ?? "failed to load users");
      return result.data.users as DeploymentUser[];
    },
  });
}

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
