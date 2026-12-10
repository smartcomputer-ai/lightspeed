import type { ReactNode } from "react";
import { InfoBox } from "@/components/ui/info-box";

/// Said where something from a shared vault would be edited, in the form
/// of a template's note: where it comes from, then that a Platform Admin
/// manages it and what can be done instead.
export function SharedVaultNote({ vault, children, className }: { vault: string; children?: ReactNode; className?: string }) {
  return (
    <InfoBox className={className} title={`Shared from vault ${vault}`}>
      A Platform Admin manages it; it cannot be changed here.{children ? <> {children}</> : null}
    </InfoBox>
  );
}
