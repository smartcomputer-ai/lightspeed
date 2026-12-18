import { useState } from "react";
import { ConfirmDialog } from "@/components/ui/confirm-dialog";
import { Button } from "@/components/ui/button";
import { Field, FieldLabel } from "@/components/ui/field";
import { Input } from "@/components/ui/input";

export function DeleteUniverseDialog({
  name,
  handle,
  protected: protectedValue,
  pending,
  onDelete,
}: {
  name: string;
  handle: string;
  protected?: boolean;
  pending?: boolean;
  onDelete: () => Promise<unknown>;
}) {
  const [confirmation, setConfirmation] = useState("");
  const [open, setOpen] = useState(false);
  return (
    <>
      <Button
        variant="ghost"
        size="sm"
        className="text-destructive"
        disabled={protectedValue || pending}
        title={protectedValue ? "Clear deletion protection in universe settings first" : undefined}
        onClick={() => { setConfirmation(""); setOpen(true); }}
      >
        Delete
      </Button>
      <ConfirmDialog
        open={open}
        onOpenChange={setOpen}
        title={<>Permanently delete {name}?</>}
        description="Stops this universe immediately and removes its resources, members and stored content in the background. This cannot be undone."
        confirmLabel="Delete permanently"
        confirmDisabled={protectedValue || pending || confirmation !== handle}
        onConfirm={onDelete}
      >
        <Field>
          <FieldLabel htmlFor={`delete-${handle}`}>Type {handle} to confirm</FieldLabel>
          <Input
            id={`delete-${handle}`}
            value={confirmation}
            onChange={(event) => setConfirmation(event.target.value)}
            autoComplete="off"
            disabled={pending}
          />
        </Field>
      </ConfirmDialog>
    </>
  );
}
