import { Navigate, useParams } from "react-router-dom";

/// Redirects an old universe URL while keeping the universe handle.
export function UniverseRedirect({ to }: { to: string }) {
  const { handle = "" } = useParams();
  return <Navigate to={`/u/${encodeURIComponent(handle)}/${to}`} replace />;
}
