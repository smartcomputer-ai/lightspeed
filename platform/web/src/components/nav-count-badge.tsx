import type { ComponentProps } from "react";
import { SidebarMenuBadge } from "@/components/ui/sidebar";

/// A count of things waiting for the caller beside a sidebar link, in the
/// warning colour, with `label` saying what is counted for screen readers.
export function NavCountBadge({ count, label, ...props }: Omit<ComponentProps<"div">, "title" | "children"> & {
  count: number;
  label: string;
}) {
  return (
    <SidebarMenuBadge
      {...props}
      title={label}
      className="bg-warning/15 text-(--note-warning-title) peer-hover/menu-button:text-(--note-warning-title) peer-data-active/menu-button:text-(--note-warning-title)"
    >
      <span aria-hidden>{count}</span>
      <span className="sr-only">{label}</span>
    </SidebarMenuBadge>
  );
}
