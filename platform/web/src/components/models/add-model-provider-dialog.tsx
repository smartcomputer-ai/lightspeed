import { useEffect, useState } from "react";
import { BackIcon } from "@/icons";
import type { SecretProvider } from "@/api";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import {
  MODEL_PROVIDER_CATALOG,
  modelProviderDefinition,
  type ModelProviderKind,
} from "./catalog";
import {
  ModelApiKeyForm,
  OpenAiCompatibleForm,
  ProviderModelList,
} from "./model-api-key";
import type { ConnectedModelProvider } from "./use-model-providers";
import type { CredentialStore } from "@/lib/credential-store";

/// Two-step dialog: pick a model provider from the catalog, then configure it.
export function AddModelProviderDialog({
  store,
  open,
  connected,
  initialKind = null,
  onOpenChange,
  onAdded,
  onChooseDefault,
}: {
  store: CredentialStore;
  open: boolean;
  /// The store's own providers; one from a shared vault is not replaced by
  /// adding, only passed over.
  connected: ConnectedModelProvider[];
  /// Pre-select a catalog entry (deep links such as `?add=openAiApiKey`).
  initialKind?: ModelProviderKind | null;
  onOpenChange: (open: boolean) => void;
  onAdded: () => void;
  onChooseDefault?: () => void;
}) {
  const [selected, setSelected] = useState<ModelProviderKind | null>(initialKind);
  useEffect(() => {
    if (open && initialKind) setSelected(initialKind);
  }, [open, initialKind]);
  const [done, setDone] = useState<SecretProvider | null>(null);
  const alreadyConnected = (kind: ModelProviderKind) =>
    connected.some((c) => c.kind === kind);

  const close = () => {
    onOpenChange(false);
    setSelected(null);
    setDone(null);
  };
  const definition = selected ? modelProviderDefinition(selected) : null;

  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (!next) close();
        else onOpenChange(true);
      }}
    >
      <DialogContent className="max-h-[90vh] overflow-y-auto sm:max-w-lg">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            {definition && !done && (
              <Button
                variant="ghost"
                size="icon-sm"
                aria-label="Back to catalog"
                onClick={() => setSelected(null)}
              >
                <BackIcon />
              </Button>
            )}
            {definition ? (
              <>
                <definition.Logo size={18} /> {definition.name}
              </>
            ) : (
              "Add model provider"
            )}
          </DialogTitle>
          {!definition && (
            <DialogDescription>
              {store.kind === "vault"
                ? "Add a model provider to this vault. Keys are encrypted by Lightspeed and never returned."
                : "Connect a model provider to this universe. Keys are encrypted by Lightspeed and never returned."}
            </DialogDescription>
          )}
        </DialogHeader>

        {!definition && (
          <div className="grid gap-2 sm:grid-cols-2">
            {MODEL_PROVIDER_CATALOG.map((entry) => {
              const existing = !entry.multiple && alreadyConnected(entry.kind);
              return (
                <button
                  key={entry.kind}
                  type="button"
                  onClick={() => setSelected(entry.kind)}
                  className="flex items-start gap-3 rounded-xl border p-3 text-left transition-colors hover:bg-muted/40 focus-visible:ring-3 focus-visible:ring-ring/50 focus-visible:outline-none"
                >
                  <span className="mt-0.5 shrink-0 text-foreground">
                    <entry.Logo size={22} />
                  </span>
                  <span className="grid gap-0.5">
                    <span className="text-sm font-medium">
                      {entry.name}
                      {existing && (
                        <span className="ml-2 rounded-full border px-1.5 py-0.5 text-[10px] font-normal text-muted-foreground">
                          connected · replace
                        </span>
                      )}
                    </span>
                    <span className="text-xs text-muted-foreground">
                      {entry.tagline}
                    </span>
                  </span>
                </button>
              );
            })}
          </div>
        )}

        {definition && done && (
          <div className="grid gap-3 text-sm">
            <p>
              Provider saved. Sessions using{" "}
              <span className="font-mono">
                model.providerId = {done.providerId}
              </span>{" "}
              pick it up on their next model call.
            </p>
            {store.kind === "universe" && (
              <ProviderModelList
                universeId={store.universeId}
                providerId={done.providerId}
              />
            )}
            <DialogFooter>
              {onChooseDefault && <Button variant="outline" onClick={() => { close(); onChooseDefault(); }}>Choose default model</Button>}
              <Button onClick={close}>Done</Button>
            </DialogFooter>
          </div>
        )}

        {definition &&
          !done &&
          (selected === "openAiApiKey" || selected === "anthropicApiKey") && (
            <ModelApiKeyForm
              store={store}
              provider={selected === "openAiApiKey" ? "openai" : "anthropic"}
              replace={alreadyConnected(selected)}
              onSaved={(provider) => {
                onAdded();
                setDone(provider);
              }}
              onCancel={() => setSelected(null)}
            />
          )}
        {definition && !done && selected === "openAiCompatible" && (
          <OpenAiCompatibleForm
            store={store}
            onSaved={(provider) => {
              onAdded();
              setDone(provider);
            }}
            onCancel={() => setSelected(null)}
          />
        )}
      </DialogContent>
    </Dialog>
  );
}
