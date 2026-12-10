import { useWatchConnected } from "@/lib/universe-watch";
import { DeleteSessionDialog } from "@/components/session/delete-session-dialog";
import { useSessionCompaction } from "@/lib/sessions/compaction";
import { useRepairOffer } from "@/lib/sessions/context-repair";
import { useDictationAvailability } from "@/lib/use-dictation";
import { ShareSessionDialog, UnshareSessionDialog, useCanShareSession, useCanUnshareSession, useSessionOwner } from "@/components/session/sharing";
import { RenameSessionDialog } from "@/components/session/rename-session-dialog";
import { EnvironmentAgentForm, type EnvironmentAgentSelection } from "@/components/session/environment-agent-form";
import { SessionDot } from "@/components/activity-dot";
import { SessionActionsMenu } from "@/components/session/session-actions-menu";
import { requestRowMenu } from "@/lib/row-menu";
import { useCallback, useEffect, useLayoutEffect, useMemo, useReducer, useRef, useState, type FormEvent, type ReactNode } from "react";
import {
  type InfiniteData,
  useInfiniteQuery,
  useMutation,
  useQuery,
  useQueryClient,
} from "@tanstack/react-query";
import { Navigate, useLocation, useNavigate, useParams, useSearchParams } from "react-router-dom";
import { AddIcon, BotIcon, ConfigureIcon, DeleteIcon, FilterIcon, LoadingIcon, QuestionIcon, RemoveIcon, SelectModeIcon, SessionCloseIcon, SessionIcon } from "@/icons";
import {
  api,
  ApiError,
  botLabel,
  type BotListResponse,
  type InlineProfile,
  type ProfileDocument,
  type ProfileSource,
  type ProfileSummary,
  type SessionListPage,
  type SessionRunAccepted,
  type SessionInteractionsResponded,
  SessionRunCancelled,
  SessionRunSteered,
  SessionRunView,
  type Environment,
  type SessionSummary,
  type SessionView,
} from "@/api";
import { Button } from "@/components/ui/button";
import { ButtonGroup } from "@/components/ui/button-group";
import { Badge } from "@/components/ui/badge";
import { Checkbox } from "@/components/ui/checkbox";
import { DropdownMenuItem } from "@/components/ui/dropdown-menu";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import { MetadataMapEditor } from "@/components/session/metadata-editor";
import { useUserPreferences } from "@/lib/user-preferences";
import { ProfileRetentionEditor } from "@/components/session/profile-retention-editor";
import { SessionConfigEditor } from "@/components/session/session-config-editor";
import { SessionSettingsDialog } from "@/components/session/session-settings-sheet";
import { SessionHistoryLoader } from "@/components/session/history-loader";
import { SetupEditorSection } from "@/components/session/setup-editor-section";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
  dialogWarpMs,
} from "@/components/ui/dialog";
import { Field, FieldDescription, FieldLabel } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { Textarea } from "@/components/ui/textarea";
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import {
  MessageScroller,
  MessageScrollerButton,
  MessageScrollerContent,
  MessageScrollerItem,
  MessageScrollerProvider,
  MessageScrollerViewport,
  useMessageScroller,
  useMessageScrollerScrollable,
} from "@/components/ui/message-scroller";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { sessionDraftKey } from "@/lib/sessions/draft";
import { SessionComposer, type ComposerHandle, type ComposerMessage, type ComposerMode } from "@/components/session/composer";
import { activeEnvironmentItems, sessionResourceItems, useSessionResources } from "@/components/session/session-resources";
import { openEnvironmentsQuery } from "@/lib/environments";
import { hasLineage, SESSION_META, sessionMetaItems, sessionName, useSessionLineage } from "@/components/session/session-meta";
import { MetaToolbar } from "@/components/meta-toolbar";
import { hasResources } from "@/lib/sessions/session-resources";
import { findFileReference, filesByHandle } from "@/lib/file-references";
import { appHref, blobHref } from "@/lib/blob-view";
import { readBlob, readBlobText } from "@/lib/blob-preview";
import { Switch } from "@/components/ui/switch";
import {
  QueuedRunsBar,
  SystemChips,
  TranscriptEntryView,
  UndeliveredResendContext,
  type QueuedRunItem,
  type UndeliveredResend,
} from "@/components/session/transcript-view";
import { RunSectionView } from "@/components/session/run-section";
import {
  InteractionCards,
  InteractionResponseContext,
  type InteractionResponder,
  type InteractionResponding,
  type InteractionValues,
  type LocalInteractionResponse,
} from "@/components/session/interaction-cards";
import { questionKey } from "@/lib/sessions/transcript";
import type { TranscriptSection } from "@/lib/sessions/run-sections";
import { ContextRepairCard } from "@/components/session/context-repair";
import { TranscriptMotionProvider } from "@/components/session/transcript-motion";
import { TranscriptLinksContext, type TranscriptLinks } from "@/components/session/tool-trace";
import { projectSubmissions, submissionReducer, type LocalSubmission } from "@/lib/sessions/submissions";
import { DetailPrompt, LoadingNote, UniverseNotFound } from "@/components/page";
import { useCreateParam } from "@/lib/create-param";
import { ReadError } from "@/components/read-error";
import { fetchHistory, useSessionTail } from "@/lib/sessions/tail";
import {
  mediaByHandle,
  mediaHandleFor,
  runInProgress,
  type ActiveRun,
  type TranscriptEntry,
  type TranscriptMedia,
} from "@/lib/sessions/transcript";
import type { SentAttachment } from "@/lib/composer-attachments";
import type { InteractionAction, InteractionView, RunView } from "@lightspeed-ai/sdk";
import { postUntilAccepted } from "@/lib/sessions/held-request";
import { queuedMessage, queuedRecoverySubmissionId, readQueuedRecovery, steeringWasNotSubmitted, storeQueuedRecovery, undeliveredMessage, type QueuedMessageRecovery } from "@/lib/sessions/queued-message";
import { useSessionConfigEditorOptions } from "@/lib/sessions/editor-options";
import { externalAgentSettingsIdle } from "@/lib/sessions/external-agent-settings";
import { controlledSessionBotId, controlledSessionOwnerLabel } from "@/lib/sessions/lifecycle-controller";
import {
  resourceFeatureDisableReasons,
  setupResourceFeatureError,
} from "@/lib/sessions/resource-features";
import { ProviderReadinessBanner } from "@/components/provider-readiness-banner";
import { modelFromConfig, modelLabel, resolveCreationModel, useModelDefaults, useModelDiscovery } from "@/lib/model-defaults";
import { useActionPermissions, useSessionClosePermission, useSessionDeletePermission, useSessionModelPermission, useSessionRenamePermission } from "@/lib/permissions";
import { useActiveUniverse, useFeature } from "@/lib/universes";
import { resolveDefaultProfile, useDefaultSessionProfile } from "@/lib/sessions/default-profile";
import { cn } from "@/lib/utils";
import {
  metadataFilterFromSearchParams,
  parseMetadataPair,
  hiddenSessionsNote,
  searchParamsWithMetadataFilter,
} from "@/lib/sessions/list-preferences";
import { SETTINGS, settings, useSetting } from "@/lib/settings";
import { forgetOpened, rememberOpened, reopensLastOpened } from "@/lib/last-opened";
import { DetailHeader } from "@/components/detail-header";
import { useDocumentTitle } from "@/lib/document-title";
import {
  LIST_CHECKBOX_INSET_CLASS,
  ListPane,
  ListPaneBody,
  ListPaneFooter,
  ListPaneHeader,
  ListPaneState,
  ListPaneToolbar,
  ListRow,
  ListRowLine,
  ListSelectionButtons,
  type ListRowExpander,
  type ListRowTree,
  type ListSelectionAction,
} from "@/components/list-pane";

/// U4a+U4d: master-detail session chat. Pane = paged session list plus
/// New session (sub-agent tree expansion arrives with engine D1 parent
/// linkage); detail = live transcript (long-poll tail) with a composer.
const SESSION_LIST_REFRESH_MS = 5_000;
/// A dead workflow emits nothing, so a working session is re-read to notice it.
const SESSION_LIVENESS_REFRESH_MS = 15_000;
/// The strip of tags under a session header (the meta toolbar in full). Off
/// for now: the header beside the title shows the same items, expanding to
/// tags on hover.
const SHOW_META_STRIP = false;
const sessionMayBeRunning = (session?: Pick<SessionView, "lifecycleStatus" | "activity" | "executionFailure">) =>
  session?.lifecycleStatus !== "closed" && session?.activity !== undefined && session.activity !== "idle" && !session.executionFailure;
const EXECUTION_FAILURE_TEXT: Record<NonNullable<SessionView["executionFailure"]>, string> = {
  failed: "This session's workflow failed.",
  terminated: "This session's workflow was stopped.",
  timedOut: "This session's workflow timed out.",
  missing: "This session's workflow no longer exists.",
};

export function SessionsPage() {
  const { universe, handle, isLoading } = useActiveUniverse();
  const { sessionId } = useParams<{ sessionId: string }>();
  const location = useLocation();
  const navigate = useNavigate();
  const canCreate = useActionPermissions(universe?.id).can("createSession");
  const [, setCreateOpen] = useCreateParam("session");
  const universeId = universe?.role ? universe.id : undefined;
  useEffect(() => {
    if (universeId && sessionId) rememberOpened(SETTINGS.lastSession(universeId), sessionId);
  }, [universeId, sessionId]);

  if (isLoading) {
    return <LoadingNote />;
  }
  if (!universe || !universe.role) {
    return (
      <div className="p-6">
        <UniverseNotFound handle={handle} />
      </div>
    );
  }
  // The session open last reopens, even when closed or filtered out of the
  // list; the list's filters stay in the address.
  const lastSession = sessionId ? null : settings.get(SETTINGS.lastSession(universe.id));
  if (lastSession && reopensLastOpened()) {
    return <Navigate replace to={`/u/${handle}/sessions/${lastSession}${location.search}`} />;
  }
  const backTo = `/u/${handle}/sessions${location.search}`;

  return (
    <div className="flex min-h-0 min-w-0 max-w-full flex-1">
      <ListPane detailOpen={Boolean(sessionId)}>
        <SessionList key={universe.id} universeId={universe.id} handle={handle!} activeId={sessionId} />
      </ListPane>
      <section className={cn("min-w-0 flex-1 flex-col", sessionId ? "flex" : "hidden md:flex")}>
        {!sessionId && <ProviderReadinessBanner universeId={universe.id} handle={handle!} />}
        {sessionId ? (
          <SessionDetail
            key={sessionDraftKey(universe.id, sessionId)}
            universeId={universe.id}
            handle={handle!}
            sessionId={sessionId}
            backTo={backTo}
            sessionHref={(target) => `/u/${handle}/sessions/${target}${location.search}`}
            onGone={() => {
              forgetOpened(SETTINGS.lastSession(universe.id), sessionId);
              navigate(backTo, { replace: true });
            }}
          />
        ) : (
          <DetailPrompt
            icon={<SessionIcon className="size-10 text-muted-foreground/60" />}
            create={canCreate ? { label: "New session", onClick: () => setCreateOpen(true) } : undefined}
          >
            Pick a session{canCreate ? ", or start one" : ""}.
          </DetailPrompt>
        )}
      </section>
    </div>
  );
}

function SessionList({
  universeId,
  handle,
  activeId,
}: {
  universeId: string;
  handle: string;
  activeId: string | undefined;
}) {
  const queryClient = useQueryClient();
  const [searchParams, setSearchParams] = useSearchParams();
  const metadataFilter = metadataFilterFromSearchParams(searchParams);
  const [filterDraft, setFilterDraft] = useState("");
  const [metadataKeyDraft, setMetadataKeyDraft] = useState("");
  const filterEntries = Object.entries(metadataFilter);
  const [preferences, setPreferences] = useSetting(SETTINGS.sessionList(universeId));
  const { showClosed, showSubagents, showControlledSessions, showSessionIds, metadataKeys } = preferences;
  const watchConnected = useWatchConnected(universeId);
  // One read for the whole list: each row's environment by name and status.
  const environments = useQuery({ ...openEnvironmentsQuery(universeId), refetchInterval: 30_000 });
  const listQuery = new URLSearchParams({ limit: "50" });
  if (!showClosed) listQuery.set("closed", "false");
  if (!showControlledSessions) listQuery.set("lifecycleControlled", "false");
  if (!showSubagents) listQuery.set("subagent", "false");
  for (const [key, value] of filterEntries) {
    listQuery.append("metadata", value ? `${key}=${value}` : key);
  }
  const pages = useInfiniteQuery({
    queryKey: ["sessions", universeId, metadataFilter, { showClosed, showControlledSessions, showSubagents }],
    queryFn: ({ pageParam }) =>
      api<SessionListPage>(
        "GET",
        `/api/ui/universes/${universeId}/sessions?${listQuery.toString()}${
          pageParam ? `&cursor=${encodeURIComponent(pageParam)}` : ""
        }`,
    ),
    initialPageParam: "",
    getNextPageParam: (last) => last.nextCursor ?? undefined,
    // Sessions can be created by runtime workflows (not only by this browser),
    // so frontend mutation invalidation alone cannot keep this list current.
    refetchInterval: watchConnected ? 60_000 : SESSION_LIST_REFRESH_MS,
    refetchIntervalInBackground: false,
  });
  const [createOpen, setCreateOpen] = useCreateParam("session");
  // The new-session dialog stays mounted until it has finished closing, so
  // its close (and a warp's fade-out) can play.
  const [createShown, setCreateShown] = useState(createOpen);
  useEffect(() => {
    if (createOpen) setCreateShown(true);
  }, [createOpen]);
  const [selecting, setSelecting] = useState(false);
  const [selectingAll, setSelectingAll] = useState(false);
  const [selected, setSelected] = useState<Set<string>>(() => new Set());
  const [bulkNotice, setBulkNotice] = useState<string | null>(null);
  // The bulk action awaiting confirmation, from the selection bar or a selected row's menu.
  const [confirming, setConfirming] = useState<"close" | "delete" | null>(null);

  const sessions = pages.data?.pages.flatMap((page) => page.sessions) ?? [];
  const tree = buildSessionTree(sessions);
  const openRows = useOpenSessionRows(tree, activeId);
  const visibleIds = sessions.map((session) => session.id);
  const selectedSessions = sessions.filter((session) => selected.has(session.id));
  const permissions = useActionPermissions(universeId);
  const mayClose = useSessionClosePermission(universeId);
  const mayDelete = useSessionDeletePermission(universeId);
  const canCreate = permissions.can("createSession");
  const canSelect = sessions.some((session) => session.lifecycleStatus === "closed" ? mayDelete(session.access) : (!session.lifecycleControlled || permissions.can("administer")) && mayClose(session.access));
  const selectedOpen = selectedSessions.filter((session) => (!session.lifecycleControlled || permissions.can("administer")) && session.lifecycleStatus !== "closed" && mayClose(session.access));
  const selectedClosed = selectedSessions.filter((session) => session.lifecycleStatus === "closed" && mayDelete(session.access));
  const allVisibleSelected = visibleIds.length > 0 && visibleIds.every((id) => selected.has(id));
  // Only metadata filters count; which sessions the list includes is its scope.
  const activeFilterCount = filterEntries.length;
  const listSearch = searchParams.toString();
  const restoredFilterUniverse = useRef<string | null>(null);

  useEffect(() => {
    if (restoredFilterUniverse.current !== universeId) {
      restoredFilterUniverse.current = universeId;
      if (searchParams.has("metadata")) {
        rememberMetadataFilter(universeId, metadataFilter);
        return;
      }
      const stored = settings.get(SETTINGS.sessionMetadataFilter(universeId));
      if (Object.keys(stored).length > 0) {
        setSearchParams(searchParamsWithMetadataFilter(searchParams, stored), { replace: true });
      }
      return;
    }
    rememberMetadataFilter(universeId, metadataFilter);
  }, [metadataFilter, searchParams, setSearchParams, universeId]);

  const updateMetadataFilter = (next: Record<string, string>) => {
    rememberMetadataFilter(universeId, next);
    setSearchParams(searchParamsWithMetadataFilter(searchParams, next), { replace: true });
    setSelected(new Set());
  };

  const addFilter = (key: string, value: string) => {
    updateMetadataFilter({ ...metadataFilter, [key]: value });
  };
  const removeFilter = (key: string) => {
    const next = { ...metadataFilter };
    delete next[key];
    updateMetadataFilter(next);
  };
  const submitFilter = (event: FormEvent) => {
    event.preventDefault();
    const pair = parseMetadataPair(filterDraft);
    if (!pair) return;
    addFilter(pair.key, pair.value);
    setFilterDraft("");
  };
  const submitMetadataKey = (event: FormEvent) => {
    event.preventDefault();
    const key = metadataKeyDraft.trim();
    if (!key || metadataKeys.includes(key)) return;
    setPreferences((current) => ({
      ...current,
      metadataKeys: [...current.metadataKeys, key],
    }));
    setMetadataKeyDraft("");
  };
  const removeMetadataKey = (key: string) => setPreferences((current) => ({
    ...current,
    metadataKeys: current.metadataKeys.filter((candidate) => candidate !== key),
  }));
  const toggleSelected = (id: string) =>
    setSelected((current) => {
      const next = new Set(current);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  const exitSelecting = () => {
    setSelecting(false);
    setSelectingAll(false);
    setSelected(new Set());
  };

  const selectAllMatching = async () => {
    setSelectingAll(true);
    setBulkNotice(null);
    try {
      let result = await pages.fetchNextPage();
      while (result.hasNextPage) result = await pages.fetchNextPage();
      const matches = (result.data?.pages.flatMap((page) => page.sessions) ?? [])
        .filter((session) => showClosed || session.lifecycleStatus !== "closed")
        .filter((session) => showSubagents || !session.origin);
      setSelected(new Set(matches.map((session) => session.id)));
    } catch (error) {
      setBulkNotice(error instanceof Error ? error.message : "Could not load all matching sessions.");
    } finally {
      setSelectingAll(false);
    }
  };

  /// The API has no bulk operation by design: the filtered list is the
  /// primitive and the client loops, a few requests at a time.
  const bulk = useMutation({
    meta: { blocking: true },
    mutationFn: async ({ action, ids }: { action: "close" | "delete"; ids: string[] }) => {
      const actionName = action === "close" ? "closeSession" : "deleteSession";
      if (!permissions.can(actionName)) throw new Error("Session permissions changed. Review the selection.");
      const results = await runBatched(ids, 6, (id): Promise<unknown> =>
        action === "close"
          ? api<SessionView>(
              "POST",
              `/api/ui/universes/${universeId}/sessions/${id}/close`,
              { force: true },
            )
          : api<SessionSummary>("DELETE", `/api/ui/universes/${universeId}/sessions/${id}`),
      );
      const failed = results.filter((result) => result.status === "rejected").length;
      return { action, done: ids.length - failed, failed };
    },
    onSuccess: (result) => {
      const verb = result.action === "close" ? "Closed" : "Deleted";
      setBulkNotice(
        `${verb} ${result.done} ${result.done === 1 ? "session" : "sessions"}${
          result.failed > 0 ? `, ${result.failed} failed` : ""
        }.`,
      );
      exitSelecting();
    },
    onError: (error) => setBulkNotice(error.message),
    onSettled: async () => {
      await queryClient.invalidateQueries({ queryKey: ["sessions", universeId] });
    },
  });
  // What can be done with the selection: the bar's buttons and a selected row's right-click menu.
  const bulkBusy = bulk.isPending || selectingAll;
  const selectionActions: ListSelectionAction[] = [
    { key: "close", label: "Close", icon: <SessionCloseIcon />, count: selectedOpen.length, destructive: true, disabled: bulkBusy, onSelect: () => setConfirming("close") },
    { key: "delete", label: "Delete", icon: <DeleteIcon />, count: selectedClosed.length, destructive: true, disabled: bulkBusy, onSelect: () => setConfirming("delete") },
  ];

  return (
    <>
      <ListPaneHeader
        title="Sessions"
        count={`${sessions.length}${pages.hasNextPage ? "+" : ""}`}
        actions={<>
            <Popover>
              <PopoverTrigger
                render={
                  <Button
                    variant="ghost"
                    size="icon-sm"
                    className={cn("relative", activeFilterCount > 0 && "text-primary")}
                    aria-label={activeFilterCount > 0
                      ? `Filter sessions, ${activeFilterCount} active`
                      : "Filter sessions"}
                  />
                }
              >
                <FilterIcon />
                {activeFilterCount > 0 && (
                  <span className="absolute -right-0.5 -top-0.5 flex size-4 items-center justify-center rounded-full bg-primary text-[9px] font-semibold text-primary-foreground">
                    {activeFilterCount}
                  </span>
                )}
              </PopoverTrigger>
              <PopoverContent align="end" className="grid gap-4 p-4">
                <h2 className="text-sm font-semibold">Filter sessions</h2>
                <div className="grid gap-2">
                  <span className="text-xs font-medium">Include</span>
                  <label className="flex cursor-action items-center gap-2 text-sm">
                    <Checkbox
                      checked={showClosed}
                      onCheckedChange={(checked) => setPreferences((current) => ({
                        ...current,
                        showClosed: checked === true,
                      }))}
                    />
                    Closed sessions
                  </label>
                  <label className="flex cursor-action items-center gap-2 text-sm">
                    <Checkbox
                      checked={showSubagents}
                      onCheckedChange={(checked) => setPreferences((current) => ({
                        ...current,
                        showSubagents: checked === true,
                      }))}
                    />
                    Sub-agent sessions
                  </label>
                  <label className="flex cursor-action items-center gap-2 text-sm">
                    <Checkbox
                      checked={showControlledSessions}
                      onCheckedChange={(checked) => setPreferences((current) => ({
                        ...current,
                        showControlledSessions: checked === true,
                      }))}
                    />
                    Managed sessions
                  </label>
                </div>
                <div className="grid gap-2 border-t pt-3">
                  <div className="flex items-center justify-between gap-2">
                    <span className="text-xs font-medium">Metadata filters</span>
                    {filterEntries.length > 0 && (
                      <button
                        type="button"
                        className="text-xs text-muted-foreground hover:text-foreground"
                        onClick={() => updateMetadataFilter({})}
                      >
                        Clear all
                      </button>
                    )}
                  </div>
                  {filterEntries.length > 0 && (
                    <div className="flex flex-wrap gap-1.5">
                      {filterEntries.map(([key, value]) => (
                        <Badge
                          key={key}
                          variant="secondary"
                          className="max-w-full gap-1 font-mono text-[11px]"
                        >
                          <span className="truncate">{value ? `${key}=${value}` : key}</span>
                          <button
                            type="button"
                            onClick={() => removeFilter(key)}
                            aria-label={`Remove filter ${key}`}
                            className="shrink-0 rounded hover:text-foreground"
                          >
                            <RemoveIcon className="size-3" />
                          </button>
                        </Badge>
                      ))}
                    </div>
                  )}
                  <form onSubmit={submitFilter} className="flex gap-2">
                    <Input
                      value={filterDraft}
                      onChange={(event) => setFilterDraft(event.target.value)}
                      placeholder="key or key=value"
                      aria-label="Metadata filter"
                      className="h-8 min-w-0 flex-1 font-mono text-xs"
                    />
                    <Button
                      type="submit"
                      variant="outline"
                      size="sm"
                      disabled={!parseMetadataPair(filterDraft)}
                    >
                      Add
                    </Button>
                  </form>
                  <p className="text-xs text-muted-foreground">
                    A key alone matches its presence. Key/value pairs match exactly.
                  </p>
                </div>
                <div className="grid gap-2 border-t pt-3">
                  <h2 className="text-sm font-semibold">Display</h2>
                  <label className="flex cursor-action items-center gap-2 text-sm">
                    <Checkbox
                      checked={showSessionIds}
                      onCheckedChange={(checked) => setPreferences((current) => ({
                        ...current,
                        showSessionIds: checked === true,
                      }))}
                    />
                    Show session IDs
                  </label>
                  <span className="mt-1 text-xs font-medium">Metadata keys to show</span>
                  {metadataKeys.length > 0 && (
                    <div className="flex flex-wrap gap-1.5">
                      {metadataKeys.map((key) => (
                        <Badge
                          key={key}
                          variant="secondary"
                          className="max-w-full gap-1 font-mono text-[11px]"
                        >
                          <span className="truncate">{key}</span>
                          <button
                            type="button"
                            onClick={() => removeMetadataKey(key)}
                            aria-label={`Stop showing metadata key ${key}`}
                            className="shrink-0 rounded hover:text-foreground"
                          >
                            <RemoveIcon className="size-3" />
                          </button>
                        </Badge>
                      ))}
                    </div>
                  )}
                  <form onSubmit={submitMetadataKey} className="flex gap-2">
                    <Input
                      value={metadataKeyDraft}
                      onChange={(event) => setMetadataKeyDraft(event.target.value)}
                      placeholder="key"
                      aria-label="Metadata key to show"
                      className="h-8 min-w-0 flex-1 font-mono text-xs"
                    />
                    <Button
                      type="submit"
                      variant="outline"
                      size="sm"
                      disabled={!metadataKeyDraft.trim() || metadataKeys.includes(metadataKeyDraft.trim())}
                    >
                      Add
                    </Button>
                  </form>
                </div>
              </PopoverContent>
            </Popover>
            {(canSelect || selecting) && <Button
              variant="ghost"
              size="icon-sm"
              // On while selecting, drawn like an open menu's button.
              aria-pressed={selecting}
              onClick={() => (selecting ? exitSelecting() : setSelecting(true))}
              aria-label={selecting ? "Exit selection" : "Select sessions"}
              title={selecting ? "Exit selection" : "Select sessions to close or delete"}
            >
              <SelectModeIcon />
            </Button>}
            {canCreate && <Button
              variant="ghost"
              size="icon-sm"
              onClick={() => setCreateOpen(true)}
              aria-label="New session"
            >
              <AddIcon />
            </Button>}
        </>}
      />
      {selecting && (
        <ListPaneToolbar className="bg-muted/40">
          <Checkbox
            // In the rows' checkbox column.
            className={LIST_CHECKBOX_INSET_CLASS}
            checked={allVisibleSelected}
            disabled={selectingAll}
            onCheckedChange={(checked) =>
              setSelected(checked === true ? new Set(visibleIds) : new Set())
            }
            aria-label="Select all listed sessions"
          />
          <span className="text-muted-foreground">
            {selected.size} selected
            {pages.hasNextPage ? ` of ${sessions.length} loaded` : ""}
          </span>
          {pages.hasNextPage && (
            <button
              type="button"
              className="text-primary hover:underline disabled:opacity-50"
              disabled={selectingAll}
              onClick={() => void selectAllMatching()}
            >
              {selectingAll ? "Loading all…" : "Select all matching"}
            </button>
          )}
          <ListSelectionButtons actions={selectionActions} />
        </ListPaneToolbar>
      )}
      <BulkActionDialog
        action="close"
        count={selectedOpen.length}
        open={confirming === "close"}
        onOpenChange={(open) => setConfirming(open ? "close" : null)}
        onConfirm={() => bulk.mutate({ action: "close", ids: selectedOpen.map((session) => session.id) })}
      />
      <BulkActionDialog
        action="delete"
        count={selectedClosed.length}
        open={confirming === "delete"}
        onOpenChange={(open) => setConfirming(open ? "delete" : null)}
        onConfirm={() => bulk.mutate({ action: "delete", ids: selectedClosed.map((session) => session.id) })}
      />
      {bulkNotice && (
        <ListPaneToolbar className="py-1.5 text-muted-foreground">
          {bulk.isPending && <LoadingIcon className="size-3 animate-spin" />}
          {bulkNotice}
          <button
            type="button"
            className="ml-auto hover:text-foreground"
            onClick={() => setBulkNotice(null)}
            aria-label="Dismiss"
          >
            <RemoveIcon className="size-3" />
          </button>
        </ListPaneToolbar>
      )}
      <ListPaneBody expand="title">
        <ListPaneState
          loading={pages.isLoading}
          error={pages.error}
          hasData={Boolean(pages.data)}
          empty={sessions.length === 0 && (
            filterEntries.length > 0
              ? "No sessions match this metadata filter."
              : hiddenSessionsNote(preferences)
                ? `No sessions to show. ${hiddenSessionsNote(preferences)}`
                : "No sessions yet."
          )}
        />
        <ul>
          {tree.map((node) => (
            <SessionTreeItem
              key={node.session.id}
              node={node}
              handle={handle}
              activeId={activeId}
              openRows={openRows}
              depth={0}
              selecting={selecting}
              selected={selected}
              onToggle={toggleSelected}
              selectionActions={selectionActions}
              showSessionIds={showSessionIds}
              metadataKeys={metadataKeys}
              search={listSearch}
              environments={environments.data}
            />
          ))}
        </ul>
      </ListPaneBody>
      {pages.hasNextPage && (
        <ListPaneFooter>
          <Button
            variant="outline"
            size="sm"
            className="w-full"
            disabled={pages.isFetchingNextPage}
            onClick={() => void pages.fetchNextPage()}
          >
            {pages.isFetchingNextPage ? "Loading…" : "Load more sessions"}
          </Button>
        </ListPaneFooter>
      )}
      {canCreate && (createOpen || createShown) && <NewSessionDialog
        universeId={universeId}
        handle={handle}
        open={createOpen}
        onOpenChange={setCreateOpen}
        onClosed={() => setCreateShown(false)}
        search={listSearch}
      />}
    </>
  );
}

/// Run `task` over `items` with at most `width` in flight; every outcome is
/// kept so the caller can count failures without aborting the rest.
export async function runBatched<T, R>(
  items: T[],
  width: number,
  task: (item: T) => Promise<R>,
): Promise<PromiseSettledResult<R>[]> {
  const results: PromiseSettledResult<R>[] = [];
  for (let at = 0; at < items.length; at += width) {
    results.push(...(await Promise.allSettled(items.slice(at, at + width).map(task))));
  }
  return results;
}

/// The confirmation of a bulk close or delete, opened by its selection
/// action (the selection bar's button or a selected row's menu).
/// Keeps the list's metadata filter for the universe's next visit. The URL
/// holds the filter while the list is open.
function rememberMetadataFilter(universeId: string, filter: Record<string, string>) {
  settings.set(SETTINGS.sessionMetadataFilter(universeId), filter).catch(() => {
    // URL-backed filtering still works when browser storage does not.
  });
}

function BulkActionDialog({
  action,
  count,
  open,
  onOpenChange,
  onConfirm,
}: {
  action: "close" | "delete";
  count: number;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onConfirm: () => void;
}) {
  const verb = action === "close" ? "Close" : "Delete";
  const noun = count === 1 ? "session" : "sessions";
  return (
    <AlertDialog open={open} onOpenChange={onOpenChange}>
      <AlertDialogContent>
        <AlertDialogHeader>
          <AlertDialogTitle>
            {verb} {count} {noun}?
          </AlertDialogTitle>
          <AlertDialogDescription>
            {action === "close"
              ? "Each permitted open session is force-closed in turn: active and queued work is cancelled and the session cannot be reopened. Other selected sessions are left alone."
              : "Each permitted closed session disappears for all universe members. History is retained. Other selected sessions are left alone."}
          </AlertDialogDescription>
        </AlertDialogHeader>
        <AlertDialogFooter>
          <AlertDialogCancel>Cancel</AlertDialogCancel>
          <AlertDialogAction
            className="bg-destructive text-white hover:bg-destructive/90"
            onClick={() => {
              onOpenChange(false);
              onConfirm();
            }}
          >
            {verb} {count} {noun}
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
}

export type SessionNode = { session: SessionSummary; children: SessionNode[] };

/// Group sub-agent sessions under their parent when the parent is in the
/// loaded page set; the parent row counts them. Children whose parent is not
/// loaded stay at the top level, their lineage in the title's tooltip; list
/// order (most recently updated first) is preserved at every level.
/// Which sessions show their sub-agents. Selecting a session opens it, one
/// level down, and the rows above it, so it is in sight, once per selection
/// (as soon as it is loaded); anything opened or closed by hand stays so
/// while the list is shown.
export function useOpenSessionRows(tree: SessionNode[], activeId: string | undefined) {
  const [open, setOpen] = useState<Set<string>>(() => new Set());
  const [openedFor, setOpenedFor] = useState<string | undefined | null>(null);
  if (activeId !== openedFor) {
    const path = activeId === undefined ? [] : sessionPath(tree, activeId);
    if (path !== null) {
      setOpenedFor(activeId);
      const ids = activeId === undefined ? path : [...path, activeId];
      if (ids.some((id) => !open.has(id))) setOpen(new Set([...open, ...ids]));
    }
  }
  return {
    isOpen: (id: string) => open.has(id),
    toggle: (id: string) =>
      setOpen((current) => {
        const next = new Set(current);
        if (next.has(id)) next.delete(id);
        else next.add(id);
        return next;
      }),
  };
}

type OpenSessionRows = ReturnType<typeof useOpenSessionRows>;

/// The ids of the sessions above the one with `id`, outermost first; null
/// when it is not loaded.
function sessionPath(nodes: SessionNode[], id: string, above: string[] = []): string[] | null {
  for (const node of nodes) {
    if (node.session.id === id) return above;
    const found = sessionPath(node.children, id, [...above, node.session.id]);
    if (found) return found;
  }
  return null;
}

export function buildSessionTree(sessions: SessionSummary[]): SessionNode[] {
  const byId = new Map(sessions.map((session) => [session.id, { session, children: [] as SessionNode[] }]));
  const roots: SessionNode[] = [];
  for (const node of byId.values()) {
    const parentId = node.session.origin?.parentSessionId;
    const parent = parentId ? byId.get(parentId) : undefined;
    if (parent && parent !== node) parent.children.push(node);
    else roots.push(node);
  }
  return roots;
}

interface SessionRowControls {
  selecting: boolean;
  selected: Set<string>;
  onToggle: (id: string) => void;
  /// What can be done with the selection: a selected row's right-click menu.
  selectionActions: readonly ListSelectionAction[];
  showSessionIds: boolean;
  metadataKeys: string[];
  search: string;
  /// The universe's open environments, naming and coloring each row's.
  environments: readonly Environment[] | undefined;
}

function SessionTreeItem({
  node,
  handle,
  activeId,
  openRows,
  depth,
  last = true,
  lines = [],
  ...controls
}: {
  node: SessionNode;
  handle: string;
  activeId: string | undefined;
  /// Which rows show their sub-agents (a caret after the title opens and closes them).
  openRows: OpenSessionRows;
  depth: number;
  /// The last of its siblings.
  last?: boolean;
  /// Per ancestor level below the root: whether that ancestor has a later sibling.
  lines?: boolean[];
} & SessionRowControls) {
  // What its children pass on: below the root, whether this row's own line runs on.
  const childLines = depth > 0 ? [...lines, !last] : [];
  const id = node.session.id;
  const count = node.children.length;
  const open = count > 0 && openRows.isOpen(id);
  return (
    <>
      <SessionListItem
        session={node.session}
        handle={handle}
        active={id === activeId}
        tree={{ depth, last, lines, children: open }}
        {...(count > 0 ? {
          expander: {
            open,
            onToggle: () => openRows.toggle(id),
            label: `${open ? "Hide" : "Show"} ${count} sub-agent${count === 1 ? "" : "s"}`,
          },
        } : {})}
        subAgentCount={count}
        firstSubAgent={node.children[0] && sessionName(node.children[0].session)}
        {...controls}
      />
      {open && node.children.map((child, index) => (
        <SessionTreeItem
          key={child.session.id}
          node={child}
          handle={handle}
          activeId={activeId}
          openRows={openRows}
          depth={depth + 1}
          last={index === node.children.length - 1}
          lines={childLines}
          {...controls}
        />
      ))}
    </>
  );
}

function SessionListItem({
  session,
  handle,
  active,
  tree,
  expander,
  subAgentCount = 0,
  firstSubAgent,
  selecting,
  selected,
  onToggle,
  selectionActions,
  showSessionIds,
  metadataKeys,
  search,
  environments,
}: {
  session: SessionSummary;
  handle: string;
  active: boolean;
  /// Its place in the tree of sessions and their sub-agents.
  tree: ListRowTree;
  /// Opens and closes its sub-agents.
  expander?: ListRowExpander;
  /// Sub-agent sessions listed directly under this row.
  subAgentCount?: number;
  /// The first sub-agent's name, for the count's tooltip.
  firstSubAgent?: string;
} & SessionRowControls) {
  const origin = session.origin ?? null;
  const isSelected = selected.has(session.id);
  const displayName = session.displayName?.trim();
  const showSecondaryId = showSessionIds && Boolean(displayName);
  const visibleMetadata = metadataKeys.flatMap((key) => {
    const value = session.metadata?.[key];
    return value === undefined ? [] : [{ key, value }];
  });
  const navigate = useNavigate();
  const to = `/u/${handle}/sessions/${session.id}${search ? `?${search}` : ""}`;
  return (
    <ListRow
      to={to}
      // Right-click: the session (opened if it is not) and its page's ⋯
      // menu, at the pointer; while selecting, on a selected row, what can
      // be done with the selection instead (ListRow decides).
      entryProps={{
        onContextMenu: (event) => {
          event.preventDefault();
          if (!active) navigate(to);
          requestRowMenu("session", session.id, event);
        },
      }}
      active={active}
      selection={selecting
        ? { checked: isSelected, onToggle: () => onToggle(session.id), label: `Select ${session.displayName ?? session.id}`, actions: selectionActions }
        : undefined}
      tree={tree}
      {...(expander ? { expander } : {})}
      indicator={<SessionDot session={session} />}
      title={displayName || session.id}
      // A closed session's title fades to its second line's colour.
      muted={session.lifecycleStatus === "closed"}
      // A sub-agent row is marked by its indent and ↳; its lineage is the
      // title's tooltip.
      titleHint={origin
        ? `Sub-agent of ${origin.parentSessionId} (depth ${origin.depth}, ${"external" in origin.agent ? `agent ${origin.agent.external.agentId} on ${origin.agent.external.environmentId}` : `profile ${origin.agent.profileId} rev ${origin.agent.revision}`})`
        : displayName ? undefined : session.id}
      marks={sessionMetaItems({
        session,
        subAgents: { count: subAgentCount, first: firstSubAgent },
        resources: activeEnvironmentItems(session.activeEnvironmentId, environments),
      })}
      meta={relativeTime(session.updatedAtMs)}
    >
      {session.lastMessagePreview && (
        <ListRowLine title={session.lastMessagePreview}>{session.lastMessagePreview}</ListRowLine>
      )}
      {showSecondaryId && <ListRowLine mono title={session.id}>{session.id}</ListRowLine>}
      {visibleMetadata.map(({ key, value }) => (
        <ListRowLine key={key} mono className="text-[11px]" title={`${key}=${value}`}>
          {key}={value}
        </ListRowLine>
      ))}
    </ListRow>
  );
}

function NewSessionDialog({
  universeId,
  handle,
  open,
  onOpenChange,
  onClosed,
  search,
}: {
  universeId: string;
  handle: string;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /** Its close has finished (animations included). */
  onClosed?: () => void;
  search: string;
}) {
  const permissions = useActionPermissions(universeId);
  const canSetRetention = permissions.can("setSessionRetention");
  const canConfigure = permissions.can("configureSession");
  const externalSessionsEnabled = useFeature("externalSessions");
  const canStartAgent = externalSessionsEnabled && canConfigure
    && permissions.can("createSession") && permissions.can("useResource");
  const [engine, setEngine] = useState<"core" | "external">("core");
  const external = canStartAgent && engine === "external";
  const [displayName, setDisplayName] = useState("");
  // Null until the member picks one: the dialog starts from the default.
  const [profileChoice, setProfileChoice] = useState<string | null>(null);
  const [step, setStep] = useState<"basics" | "setup">("basics");
  const [inlineProfile, setInlineProfile] = useState<InlineProfile | null>(null);
  const [configError, setConfigError] = useState<string | null>(null);
  const [retentionError, setRetentionError] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const navigate = useNavigate();
  const queryClient = useQueryClient();

  const profiles = useQuery({
    queryKey: ["profiles", universeId],
    queryFn: () => api<ProfileSummary[]>("GET", `/api/ui/universes/${universeId}/profiles`),
    enabled: open && !external,
  });
  const { universe } = useActiveUniverse();
  const profileDefaults = useDefaultSessionProfile(universe);
  const defaultProfile = resolveDefaultProfile(
    profileDefaults.universeDefault,
    profileDefaults.personal,
    profiles.data?.map((profile) => profile.profileId),
  );
  const defaultProfileId = defaultProfile.profileId ?? "";
  const profileId = profileChoice ?? defaultProfileId;
  // The default is checked against the profiles first: one deleted since
  // it was chosen is skipped.
  const defaultPending = profileChoice === null && profiles.isLoading;
  const selectedProfile = useQuery({
    queryKey: ["profile", universeId, profileId],
    queryFn: () =>
      api<ProfileDocument>("GET", `/api/ui/universes/${universeId}/profiles/${profileId}`),
    enabled: open && !external && Boolean(profileId),
  });
  const editorOptions = useSessionConfigEditorOptions(universeId, open && step === "setup");
  const defaults = useModelDefaults(universeId, open && !external);
  const creationProfile = profileForCreate(profileId, canConfigure ? inlineProfile : null, selectedProfile.data);
  const effectiveModel = resolveCreationModel(
    creationProfile.kind === "inline" ? modelFromConfig(creationProfile.profile.config) : null,
    creationProfile.kind === "named" ? modelFromConfig(selectedProfile.data?.config) : null,
    defaults.data,
  );
  const modelPending = defaultPending || Boolean(profileId && !inlineProfile && selectedProfile.isLoading)
    || (!effectiveModel.model && defaults.isLoading);
  const modelMissing = !modelPending && Boolean(defaults.data) && !effectiveModel.model;
  const modelSummary = (
    <div className="grid gap-2">
      <p className="text-sm">
        <span className="text-muted-foreground">
          {creationProfile.kind === "named" ? "Profile model" : effectiveModel.source}:{" "}
        </span>
        {modelPending ? "Loading…" : effectiveModel.model ? modelLabel(effectiveModel.model) : defaults.error ? "Could not load default" : "Not selected"}
      </p>
      <ProviderReadinessBanner universeId={universeId} handle={handle} model={effectiveModel.model ?? (defaults.data ? null : undefined)} enabled={open && !modelPending} className="rounded-lg border" />
    </div>
  );
  // Creating sends the dialog off to warp (see launch): it closes once the
  // session exists and the warp has built up, fading out over the new
  // session, which opens behind it.
  const [warp, setWarp] = useState(false);
  const warpStarted = useRef(0);
  useEffect(() => {
    if (open) setWarp(false);
  }, [open]);

  const create = useMutation({
    mutationFn: (selection?: EnvironmentAgentSelection) =>
      api<SessionView>("POST", `/api/ui/universes/${universeId}/sessions`, {
        ...(displayName.trim() ? { displayName: displayName.trim() } : {}),
        ...(selection ? { engine: selection } : { profile: creationProfile }),
      }),
    onSuccess: async (session) => {
      await queryClient.invalidateQueries({ queryKey: ["sessions", universeId] });
      const target = session.id;
      setDisplayName("");
      setProfileChoice(null);
      setEngine("core");
      setStep("basics");
      setInlineProfile(null);
      setConfigError(null);
      setRetentionError(null);
      setError(null);
      // The new session opens behind the warp; the dialog (open while the
      // address asks for it) stays until the warp has built up, then closes,
      // which fades it all out over the session.
      const path = `/u/${handle}/sessions/${target}`;
      const nextSearch = new URLSearchParams(search);
      navigate(`${path}?${nextSearch}`);
      nextSearch.delete("new");
      const remaining = Math.max(0, dialogWarpMs() - (performance.now() - warpStarted.current));
      window.setTimeout(
        () => navigate(`${path}${nextSearch.size ? `?${nextSearch}` : ""}`, { replace: true }),
        remaining,
      );
    },
    onError: (err) => {
      // Called off: the dialog comes back with the error.
      setWarp(false);
      setError(err.message);
    },
  });

  /// Creates the session and sends the dialog off to warp meanwhile.
  const launch = (selection?: EnvironmentAgentSelection) => {
    warpStarted.current = performance.now();
    setWarp(true);
    create.mutate(selection);
  };

  const submit = (event: FormEvent) => {
    event.preventDefault();
    const resourceError = setupResourceFeatureError(
      inlineProfile ?? selectedProfile.data ?? {},
    );
    if (modelPending || modelMissing || (creationProfile.kind === "named" && selectedProfile.error)) return;
    if (configError || retentionError || resourceError) {
      setError(configError ? `Config: ${configError}` : retentionError ? `Retention: ${retentionError}` : resourceError);
      return;
    }
    launch();
  };

  const changeOpen = (next: boolean) => {
    onOpenChange(next);
    if (!next && !create.isPending) {
      setDisplayName("");
      setProfileChoice(null);
      setEngine("core");
      setStep("basics");
      setInlineProfile(null);
      setConfigError(null);
      setRetentionError(null);
      setError(null);
    }
  };

  const customize = () => {
    if (inlineProfile) {
      setStep("setup");
      return;
    }
    if (profileId && !selectedProfile.data) return;
    setInlineProfile(
      profileId && selectedProfile.data
        ? inlineProfileFromDocument(selectedProfile.data)
        : {},
    );
    setStep("setup");
  };
  const resourceFeatureError = inlineProfile
    ? setupResourceFeatureError(inlineProfile)
    : null;

  const nameField = (
    <Field>
      <FieldLabel htmlFor="new-session-name">Name</FieldLabel>
      <Input
        id="new-session-name"
        value={displayName}
        onChange={(e) => setDisplayName(e.target.value)}
        placeholder="Scratch chat"
        autoFocus
      />
    </Field>
  );

  return (
    <Dialog open={open} onOpenChange={changeOpen} onOpenChangeComplete={(next) => { if (!next) onClosed?.(); }}>
      <DialogContent
        starscape
        warp={warp}
        className={step === "setup"
          ? "h-[min(92dvh,900px)] grid-rows-[auto_minmax(0,1fr)_auto] gap-0 p-0 sm:max-w-4xl"
          : "max-h-[92dvh] overflow-y-auto"}
      >
        {step === "basics" ? (
          <>
            <DialogHeader>
              <DialogTitle>New session</DialogTitle>
              <DialogDescription>
                {external ? "Choose an installed agent to run in an environment."
                  : canConfigure ? "Start from a named profile or customize an inline setup for this session."
                  : "Start with the universe defaults or choose an existing profile."}
              </DialogDescription>
            </DialogHeader>
            {canStartAgent && (
              <ButtonGroup aria-label="Session engine">
                {(["core", "external"] as const).map((value) => (
                  <Button key={value} type="button" size="sm"
                    aria-pressed={engine === value} disabled={create.isPending}
                    onClick={() => { setEngine(value); setError(null); }}>
                    {value === "core" ? "Lightspeed" : "External Agent"}
                  </Button>
                ))}
              </ButtonGroup>
            )}
            {external ? (
              <EnvironmentAgentForm universeId={universeId} error={error} pending={create.isPending}
                onCancel={() => changeOpen(false)} onLaunch={launch}>
                {nameField}
              </EnvironmentAgentForm>
            ) : (
              <form onSubmit={submit} className="grid gap-4">
                {nameField}
                <Field>
                  <FieldLabel>Profile</FieldLabel>
                  <Select
                    value={profileId}
                    onValueChange={(value) => {
                      setProfileChoice(value as string);
                      setInlineProfile(null);
                      setConfigError(null);
                      setRetentionError(null);
                      setError(null);
                    }}
                  >
                    <SelectTrigger className="w-full">
                      <SelectValue>
                        {(value: string) =>
                          value
                            ? (profiles.data?.find((p) => p.profileId === value)?.displayName ?? value)
                            : "No profile"
                        }
                      </SelectValue>
                    </SelectTrigger>
                    <SelectContent>
                      <SelectItem value="">
                        No profile{defaultProfileId === "" && <DefaultMark />}
                      </SelectItem>
                      {(profiles.data ?? []).map((profile) => (
                        <SelectItem key={profile.profileId} value={profile.profileId}>
                          {profile.displayName ?? profile.profileId}
                          {profile.profileId === defaultProfileId && <DefaultMark />}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                  {profiles.data && (profileId !== defaultProfileId ? (
                    <FieldDescription>
                      <Button type="button" variant="link" size="xs" className="h-auto px-0"
                        onClick={() => profileDefaults.setPersonalDefault(profileId || null)}>
                        Make this my default
                      </Button>
                    </FieldDescription>
                  ) : defaultProfile.source !== "none" && (
                    <FieldDescription>
                      {defaultProfile.source === "personal" ? "Your default for new sessions." : "This universe's default for new sessions."}
                    </FieldDescription>
                  ))}
                </Field>
                {modelSummary}
                {canConfigure && <Button
                  type="button"
                  variant="outline"
                  disabled={Boolean(profileId) && selectedProfile.isLoading}
                  onClick={customize}
                >
                  {inlineProfile ? "Edit customized setup" : "Customize setup…"}
                </Button>}
                <p className="text-xs text-muted-foreground">
                  A new session is private: you and the universe Owners see it until you share it.
                </p>
                {selectedProfile.error && (
                  <p className="text-sm text-destructive">{selectedProfile.error.message}</p>
                )}
                {error && <p className="text-sm text-destructive">{error}</p>}
                <DialogFooter>
                  <Button type="button" variant="outline" onClick={() => changeOpen(false)}>
                    Cancel
                  </Button>
                  <Button type="submit" disabled={create.isPending || modelPending || modelMissing || (creationProfile.kind === "named" && Boolean(selectedProfile.error))}>
                    {create.isPending ? "Creating…" : "Create"}
                  </Button>
                </DialogFooter>
              </form>
            )}
          </>
        ) : (
          <>
            <DialogHeader className="border-b p-6 pr-14">
              <DialogTitle>Configure new session</DialogTitle>
              <DialogDescription>
                {profileId
                  ? `Customized from ${profiles.data?.find((profile) => profile.profileId === profileId)?.displayName ?? profileId}.`
                  : "Inline setup for this session."}
              </DialogDescription>
            </DialogHeader>
            <div className="min-h-0 space-y-5 overflow-y-auto p-6">
              {modelSummary}
              <InlineSetupEditor
                canSetRetention={canSetRetention}
                value={inlineProfile ?? {}}
                options={editorOptions}
                onValidityChange={setConfigError}
                onRetentionValidityChange={setRetentionError}
                onChange={setInlineProfile}
              />
            </div>
            <div className="grid gap-2 border-t p-4">
              {resourceFeatureError && (
                <p className="text-sm text-destructive">{resourceFeatureError}</p>
              )}
              {error && <p className="text-sm text-destructive">{error}</p>}
              <DialogFooter>
                <Button type="button" variant="outline" onClick={() => setStep("basics")}>
                  Back
                </Button>
                {profileId && selectedProfile.data && (
                  <Button
                    type="button"
                    variant="outline"
                    onClick={() => setInlineProfile(inlineProfileFromDocument(selectedProfile.data!))}
                  >
                    Reset to profile
                  </Button>
                )}
                <Button
                  type="button"
                  disabled={create.isPending || modelPending || modelMissing || Boolean(configError || retentionError || resourceFeatureError)}
                  onClick={() => launch()}
                >
                  {create.isPending ? "Creating…" : "Create session"}
                </Button>
              </DialogFooter>
            </div>
          </>
        )}
      </DialogContent>
    </Dialog>
  );
}

/// Marks the default choice in the profile picker.
function DefaultMark() {
  return <span className="ml-1.5 text-xs text-muted-foreground">Default</span>;
}

function InlineSetupEditor({
  canSetRetention,
  value,
  options,
  onValidityChange,
  onRetentionValidityChange,
  onChange,
}: {
  canSetRetention: boolean;
  value: InlineProfile;
  options: ReturnType<typeof useSessionConfigEditorOptions>;
  onValidityChange: (message: string | null) => void;
  onRetentionValidityChange: (message: string | null) => void;
  onChange: (profile: InlineProfile) => void;
}) {
  const change = (mutate: (next: InlineProfile) => void) => {
    const next = structuredClone(value);
    mutate(next);
    onChange(next);
  };
  const instructions = value.instructions?.type === "text" ? value.instructions.text : "";

  return (
    <div className="grid gap-8">
      <SetupEditorSection title="Instructions" description="System prompt applied when the session starts.">
        {value.instructions?.type === "textRef" ? (
          <p className="text-sm text-muted-foreground">
            This profile uses a blob-backed instruction. Editing replaces it with inline text.
          </p>
        ) : null}
        <Textarea
          className="min-h-32 resize-y field-sizing-fixed p-3"
          value={instructions}
          onChange={(event) => change((next) => {
            if (event.target.value) next.instructions = { type: "text", text: event.target.value };
            else delete next.instructions;
          })}
          spellCheck={false}
        />
      </SetupEditorSection>
      <SetupEditorSection
        title="Model configuration"
        description="Choose a model or inherit the universe default. Unset reasoning uses the model's default."
      >
        <SessionConfigEditor
          value={value.config}
          mcpServers={options.mcpServers}
          workspaces={options.workspaces}
          workspacesLoading={options.workspacesLoading}
          models={options.models}
          apiKinds={options.apiKinds}
          defaultModelLabel={options.defaultModelLabel}
          defaultModel={options.defaultModel}
          profiles={options.profiles}
          environments={options.environments}
          mcpToolDiscovery={options.mcpToolDiscovery}
          featureDisableReasons={resourceFeatureDisableReasons(value)}
          metadataSetup={(
            <MetadataMapEditor
              value={value.metadata}
              onChange={(metadata) => change((next) => {
                if (metadata) next.metadata = metadata;
                else delete next.metadata;
              })}
            />
          )}
          metadataDescription="Metadata copied onto the new session. It helps with filtering and does not affect how the session runs."
          retentionSetup={canSetRetention && (
            <ProfileRetentionEditor
              value={value.retention?.deleteAfterCloseMs}
              onValidityChange={onRetentionValidityChange}
              onChange={(deleteAfterCloseMs) => change((next) => {
                if (deleteAfterCloseMs !== undefined) next.retention = { deleteAfterCloseMs };
                else delete next.retention;
              })}
            />
          )}
          retentionDescription="Automatic deletion for this new root session after it closes."
          onValidityChange={onValidityChange}
          onChange={(config) => change((next) => {
            if (config) next.config = config;
            else delete next.config;
          })}
        />
      </SetupEditorSection>
    </div>
  );
}

function inlineProfileFromDocument(document: ProfileDocument): InlineProfile {
  const profile: InlineProfile = {};
  if (document.metadata) profile.metadata = structuredClone(document.metadata);
  if (document.retention) profile.retention = structuredClone(document.retention);
  if (isRecord(document.config)) profile.config = structuredClone(document.config);
  if (isRecord(document.instructions)) profile.instructions = structuredClone(document.instructions) as InlineProfile["instructions"];
  return profile;
}

function profileForCreate(
  profileId: string,
  inlineProfile: InlineProfile | null,
  selectedProfile: ProfileDocument | undefined,
): ProfileSource {
  if (!inlineProfile) {
    return profileId
      ? { kind: "named", profileId }
      : { kind: "inline", profile: {} };
  }
  if (profileId && selectedProfile) {
    const original = inlineProfileFromDocument(selectedProfile);
    if (JSON.stringify(original) === JSON.stringify(inlineProfile)) {
      return { kind: "named", profileId };
    }
  }
  return { kind: "inline", profile: inlineProfile };
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return Boolean(value) && typeof value === "object" && !Array.isArray(value);
}

/** Key by sessionDraftKey: local submissions and render identities belong to this mount. */
export function SessionDetail({
  universeId,
  handle,
  sessionId,
  backTo = `/u/${handle}/sessions`,
  embedded = false,
  embeddedHeader,
  sessionHref,
  onGone,
}: {
  universeId: string;
  handle: string;
  sessionId: string;
  backTo?: string;
  /**
   * Rendered inside another surface (a bot's Chat tab): no back link, and a
   * controlled session takes plain input — the bot page is where its operator
   * talks to it, so there is nothing to override.
   */
  embedded?: boolean;
  /**
   * Embedded, a header of its own in place of the page's: `title` names
   * what is open (a switcher, say), beside the session's meta toolbar as
   * its page shows it (without who drives it: the surrounding page says
   * that), and `actions` its ⋯ menu.
   */
  embeddedHeader?: { title: ReactNode; actions?: ReactNode };
  /** Where lineage links go; defaults to the Sessions page. */
  sessionHref?: (sessionId: string) => string;
  /**
   * The session no longer exists: deleted here, or not found when read.
   * Without it, deleting goes back to `backTo` and a missing session shows
   * its read error.
   */
  onGone?: () => void;
}) {
  const dictation = useDictationAvailability(universeId);
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const session = useQuery({
    queryKey: ["session", universeId, sessionId],
    queryFn: () =>
      api<SessionView>(
        "GET",
        `/api/ui/universes/${universeId}/sessions/${sessionId}`,
      ),
    refetchInterval: (query) => sessionMayBeRunning(query.state.data) ? SESSION_LIVENESS_REFRESH_MS : false,
  });
  const notFound = session.error instanceof ApiError && session.error.status === 404;
  useEffect(() => {
    if (notFound) onGone?.();
  }, [notFound, onGone]);
  const tail = useSessionTail(universeId, sessionId);
  const title = session.data?.displayName ?? sessionId.slice(0, 24);
  // Embedded, the surrounding page names what is open.
  useDocumentTitle(embedded ? [] : [title]);
  const compaction = useSessionCompaction(universeId, sessionId, session.data);
  const owner = useSessionOwner(universeId, session.data?.access);
  const canShare = useCanShareSession(universeId, session.data?.access, Boolean(session.data?.origin));
  const mayUnshare = useCanUnshareSession(universeId, session.data?.access, Boolean(session.data?.origin));
  const [submissions, updateSubmission] = useReducer(submissionReducer, []);
  const submissionScope = JSON.stringify([universeId, sessionId]);
  const currentScope = useRef<string | null>(submissionScope);
  useEffect(() => {
    currentScope.current = submissionScope;
    return () => { currentScope.current = null; };
  }, [submissionScope]);
  const [notices, setNotices] = useState<{ id: string; text: string }[]>([]);
  const [stoppingRunId, setStoppingRunId] = useState<string | null>(null);
  const [cancellingQueued, setCancellingQueued] = useState<Set<string>>(() => new Set());
  const [steeringQueued, setSteeringQueued] = useState<string | null>(null);
  const queueActions = useRef(new Set<string>());
  const [recoveredMessages, setRecoveredMessages] = useState<QueuedMessageRecovery[]>([]);
  useEffect(() => {
    setRecoveredMessages((prev) => [
      ...prev.filter((item) => item.scope !== submissionScope), ...readQueuedRecovery(submissionScope),
    ]);
  }, [submissionScope]);
  const [followRequest, setFollowRequest] = useState(0);
  const [sendError, setSendError] = useState<string | null>(null);
  const [closeError, setCloseError] = useState<string | null>(null);
  const [closeOpen, setCloseOpen] = useState(false);
  const [shareOpen, setShareOpen] = useState(false);
  const [renameOpen, setRenameOpen] = useState(false);
  const [unshareOpen, setUnshareOpen] = useState(false);
  const [deleteOpen, setDeleteOpen] = useState(false);
  const permissions = useActionPermissions(universeId);
  const mayClose = useSessionClosePermission(universeId);
  const mayDelete = useSessionDeletePermission(universeId);
  const mayRename = useSessionRenamePermission(universeId);
  const mayChooseModel = useSessionModelPermission(universeId);
  const canControl = permissions.can("controlSession");
  const coreSession = session.data?.engine !== "external";
  const coreConfigAvailable = Boolean(session.data) && coreSession;
  const modelDiscovery = useModelDiscovery(universeId, coreConfigAvailable);
  const canViewSettings = Boolean(session.data) && permissions.can("read");
  const canConfigure = canViewSettings && permissions.can("configureSession");
  const canConfigureCore = coreSession && canConfigure;
  // A creator may switch its own session's model without configuring it.
  const canChooseModel = coreSession && mayChooseModel(session.data?.access);
  // The session's model as discovery lists it, for what it reads.
  const sessionRoute = modelFromConfig(session.data?.config);
  const sessionModel = sessionRoute ? modelDiscovery.data?.models?.find((option) =>
    option.providerId === sessionRoute.providerId && option.apiKind === sessionRoute.apiKind && option.model === sessionRoute.model) : undefined;
  const canStop = permissions.can("stopSession");
  const canClose = mayClose(session.data?.access);
  const canDelete = mayDelete(session.data?.access);
  // Of any engine and in any state: the name is a label on the record.
  const canRename = mayRename(session.data?.access);
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [responding, setResponding] = useState<InteractionResponding | null>(null);
  const [interactionError, setInteractionError] = useState<{
    interactionId: string;
    message: string;
  } | null>(null);
  // Responses sent from here, shown on their question rows until the
  // response events arrive.
  const [respondedLocally, setRespondedLocally] = useState<ReadonlyMap<string, LocalInteractionResponse>>(() => new Map());

  const { showRunStatistics, collapseCompletedRuns, showSessionResources } = useUserPreferences();
  const resources = useSessionResources(
    universeId, session.data?.config, session.data?.activeEnvironmentId, showSessionResources && Boolean(session.data),
  );
  const entries = tail.transcript.entries;
  const loadFullText = useCallback(
    (blobRef: string) => {
      const page = blobHref(handle, blobRef, { session: sessionId });
      return readBlobText(universeId, blobRef, page && appHref(page));
    },
    [universeId, handle, sessionId],
  );
  const activeRun = tail.transcript.activeRun;
  const queuedRuns = tail.transcript.queuedRuns;
  const runRevision = tail.transcript.runRevision;

  // The session view is authoritative for run state; fold it into the tail
  // whenever it arrives (forward moves only), and refresh it on every run
  // lifecycle change the tail reports so queued-run text and terminal
  // statuses stay current.
  const reconcileRuns = tail.reconcileRuns;
  const sessionRuns = session.data?.runs;
  const sessionActiveRun = session.data?.activeRun;
  // Every open interaction of the session, including questions that stay
  // open after the run that asked them has ended.
  const pendingInteractions = session.data?.pendingInteractions ?? [];
  useEffect(() => {
    if (tail.phase === "live") {
      reconcileRuns([...(sessionRuns ?? []), ...(sessionActiveRun ? [sessionActiveRun] : [])]);
    }
  }, [sessionRuns, sessionActiveRun, tail.phase, reconcileRuns]);
  const refetchSession = session.refetch;
  useEffect(() => {
    if (runRevision > 0) {
      void refetchSession();
    }
  }, [runRevision, refetchSession]);

  const submissionView = useMemo(
    () => projectSubmissions(tail.transcript, submissions),
    [tail.transcript, submissions],
  );
  const { sections: displaySections, inlinePending: pendingInTranscript, pendingRuns: resolvedPending } = submissionView;

  useEffect(() => {
    if (stoppingRunId && tail.transcript.runPhases.get(stoppingRunId) === "terminal") {
      setStoppingRunId(null);
    }
    setCancellingQueued((prev) => {
      if (prev.size === 0) {
        return prev;
      }
      const next = new Set(
        [...prev].filter((runId) => tail.transcript.runPhases.get(runId) !== "terminal"),
      );
      return next.size === prev.size ? prev : next;
    });
  }, [runRevision, tail.transcript.runPhases, stoppingRunId]);

  // The run to steer or stop: the tail's active run, or — before the tail
  // has reported it — the run the engine just accepted as running.
  const steerTargetRunId =
    activeRun?.runId ??
    resolvedPending.find(
      (message) =>
        message.runId &&
        (tail.transcript.runPhases.has(message.runId)
          ? tail.transcript.runPhases.get(message.runId) === "running"
          : message.status === "running" || message.status === "parked"),
    )?.runId ??
    null;
  const runActive = runInProgress(tail.transcript) || resolvedPending.length > 0;
  const stopping = stoppingRunId !== null && steerTargetRunId === stoppingRunId;
  const supportsSteering = coreSession || session.data?.supportsSteering === true;
  const canSteer = supportsSteering && canControl && steerTargetRunId !== null && !(activeRun?.cancelling ?? false) && !stopping;
  const queuedItems: QueuedRunItem[] = [
    ...submissionView.queuedRuns.map((run) => {
      const sent = resolvedPending.find((message) => message.runId === run.runId);
      return {
        key: sent?.id ?? run.runId,
        runId: run.runId,
        text: queuedRunText(run.runId, sessionRuns, resolvedPending),
        cancelling: cancellingQueued.has(run.runId),
        steering: steeringQueued === run.runId,
      };
    }),
    ...resolvedPending
      .filter(
        (message) =>
          submissionView.queued.has(message.id) &&
          !submissionView.queuedRuns.some(run => run.runId === message.runId),
      )
      .map((message) => ({
        key: message.id,
        runId: message.runId ?? null,
        text: message.text || attachmentSummary(message.media),
        cancelling: message.runId !== null && cancellingQueued.has(message.runId),
        steering: message.runId !== null && steeringQueued === message.runId,
      })),
  ];
  const closed = session.data?.lifecycleStatus === "closed";
  const repair = useRepairOffer({
    universeId,
    sessionId,
    canControl,
    closed,
    busy: runActive || queuedItems.length > 0 || Boolean(sessionActiveRun),
    runs: sessionRuns,
    entries: session.data?.activeContext?.entries,
  });
  const integration = session.data?.integration;
  const controlled = session.data?.lifecycleControlled === true;
  const managerLabel = controlledSessionOwnerLabel(integration);
  const owningBotId = controlledSessionBotId(integration, session.data?.metadata);
  // With bots switched off, a bot's session reads as controlled, with no way
  // into the hidden bot page and no roster to name its peers.
  const botsOn = useFeature("bots");
  // A bot's sessions stay shared with the universe, like the bot.
  const canUnshare = mayUnshare && !owningBotId;
  const owningBotHref = owningBotId && botsOn
    ? `/u/${handle}/bots/${encodeURIComponent(owningBotId)}/chat/${encodeURIComponent(sessionId)}`
    : null;
  // Emit rows and event bands name peer bots; only a bot's own sessions
  // carry that traffic, and only bot managers may list the roster.
  const botDirectory = useQuery({
    queryKey: ["bots", universeId],
    queryFn: () => api<BotListResponse>("GET", `/api/ui/universes/${universeId}/bots`),
    enabled: owningBotId !== null && botsOn,
    staleTime: 60_000,
    retry: false,
  });
  const botRoster = botDirectory.data?.bots;
  const owningBot = owningBotId ? botRoster?.find((bot) => bot.botId === owningBotId) : undefined;
  // The session's meta items, drawn compact beside the title and full in
  // the strip under the header. The strip shows while there are resources
  // (when wanted) or a lineage to show.
  const lineage = useSessionLineage({ universeId, sessionId, origin: session.data?.origin, runRevision });
  const resourcesShown = showSessionResources && Boolean(session.data) && hasResources(resources);
  const meta = session.data ? sessionMetaItems({
    session: session.data,
    controller: owningBotHref
      ? { bot: true, botId: owningBotId ?? undefined, label: owningBot ? botLabel(owningBot) : owningBotId ?? "a bot", href: owningBotHref }
      : { bot: false, label: managerLabel },
    lineage,
    lineageHref: sessionHref ?? ((target: string) => `/u/${handle}/sessions/${target}`),
    onOpenAgentSettings: !coreSession && canViewSettings ? () => setSettingsOpen(true) : undefined,
    resources: resourcesShown
      ? sessionResourceItems({ resources, handle, universeId, onConfigure: !embedded && canConfigureCore ? () => setSettingsOpen(true) : undefined })
      : [],
  }) : [];
  const showStrip = SHOW_META_STRIP && meta.length > 0 && (resourcesShown || hasLineage(lineage));
  const loadMedia = useCallback(
    (blobRef: string, mime: string) => readBlob(universeId, blobRef, mime),
    [universeId],
  );
  const transcriptMedia = useMemo(() => mediaByHandle(entries), [entries]);
  const transcriptFiles = useMemo(() => filesByHandle(entries), [entries]);
  const transcriptLinks = useMemo<TranscriptLinks>(() => {
    const names = new Map((botRoster ?? []).map((bot) => [bot.botId, botLabel(bot)]));
    const href = sessionHref ?? ((target: string) => `/u/${handle}/sessions/${target}`);
    return {
      botName: (botId) => names.get(botId),
      sessionHref: href,
      // A browser address: these links open in a new tab, outside the router.
      blobHref: (blobRef, hints) => {
        const path = blobHref(handle, blobRef, { ...hints, session: sessionId });
        return path && appHref(path);
      },
      navigate: (target) => void navigate(target),
      loadMedia,
      mediaByHandle: transcriptMedia,
      filesByHandle: transcriptFiles,
      fileReferenceSource: {
        universeId, sessionId,
        load: (handle, signal) => findFileReference(handle, (before) => fetchHistory(universeId, sessionId, before, signal)),
      },
    };
  }, [botRoster, sessionHref, handle, sessionId, navigate, loadMedia, transcriptMedia, transcriptFiles, universeId]);
  // Operator override: the engine happily admits direct runs on a controlled
  // session (they queue like any client run), so the gate here is policy,
  // not capability. Off by default because direct input bypasses the
  // manager's ingress; resets when the operator navigates away.
  const controlledGate = controlled && !embedded;
  const [directInput, setDirectInput] = useState(false);
  // Who may not send here: a reader, anyone once the session is closed, and
  // an operator who has not switched a controlled session to direct input.
  const sendingOff = !canControl || closed || (controlledGate && !directInput);
  const queueSteerTarget = useRef<string | null>(null);
  queueSteerTarget.current = canSteer && canStop && !closed && (!controlledGate || directInput) ? steerTargetRunId : null;
  useEffect(() => {
    setDirectInput(false);
  }, [sessionId]);

  useEffect(() => {
    if (settingsOpen && !runActive) {
      void session.refetch();
    }
  }, [settingsOpen, runActive]);

  const send = async (message: ComposerMessage, mode: ComposerMode | null, submissionId: string = crypto.randomUUID()) => {
    if (!canControl) return false;
    if (currentScope.current === submissionScope) setSendError(null);
    if (mode === "steer") {
      const result = await steer(message);
      if (!result.ok && currentScope.current === submissionScope) {
        setSendError(result.error instanceof Error ? result.error.message : String(result.error));
      }
      return result.ok;
    }
    const { text } = message;
    const media = echoMedia(message.attachments);
    // The submission id doubles as the engine idempotency key: a retried
    // POST returns the original run instead of starting a second one.
    updateSubmission({ type: "send", submission: {
      id: submissionId, kind: "run", text, media, runId: null, queued: runActive,
    } });
    try {
      const accepted = await postUntilAccepted(
        () => api<SessionRunAccepted>(
          "POST",
          `/api/ui/universes/${universeId}/sessions/${sessionId}/messages`,
          {
            text,
            submissionId,
            ...(message.attachments.length ? { attachments: message.attachments.map(wireAttachment) } : {}),
            ...(canChooseModel && message.options ? { options: message.options } : {}),
          },
        ),
        () => currentScope.current === submissionScope,
      );
      if (!accepted) return true;
      if (currentScope.current === submissionScope) setFollowRequest((request) => request + 1);
      updateSubmission({ type: "accepted", id: submissionId,
        runId: accepted.run.id, status: accepted.run.status });
      if (["completed", "cancelled", "failed"].includes(accepted.run.status)) void session.refetch();
      return true;
    } catch (error) {
      if (currentScope.current === submissionScope) {
        updateSubmission({ type: "withdrawn", id: submissionId });
        setSendError(error instanceof Error ? error.message : String(error));
      }
      return false;
    }
  };

  const steer = async (
    { text, attachments }: ComposerMessage, runId = steerTargetRunId,
  ): Promise<{ ok: true } | { ok: false; error: unknown }> => {
    if (!canControl) return { ok: false, error: new Error("You have read-only access to this session.") };
    if (!runId) {
      return { ok: false, error: new Error(
        "There is no run to steer yet — wait a moment and try again, or press Enter to queue it.",
      ) };
    }
    const id = crypto.randomUUID();
    if (currentScope.current === submissionScope) {
      updateSubmission({ type: "send", submission: {
        id, kind: "steering", runId, text, media: echoMedia(attachments), queued: false,
      } });
    }
    try {
      const accepted = await postUntilAccepted(
        () => api<SessionRunSteered>(
          "POST",
          `/api/ui/universes/${universeId}/sessions/${sessionId}/runs/${runId}/steer`,
          {
            text,
            submissionId: id,
            ...(attachments.length ? { attachments: attachments.map(wireAttachment) } : {}),
          },
        ),
        () => currentScope.current === submissionScope,
      );
      if (accepted) updateSubmission({ type: "accepted", id,
        runId, steeringId: accepted.steeringId });
      if (currentScope.current === submissionScope) setFollowRequest((request) => request + 1);
      return { ok: true };
    } catch (error) {
      updateSubmission({ type: "withdrawn", id });
      return { ok: false, error };
    }
  };

  /// The composer's model choice becomes the session default. Config
  /// replacement needs an idle session and the revision last read.
  const saveModelDefault = async (config: Record<string, unknown>) => {
    if (!canChooseModel) return;
    const current = session.data;
    if (!current) return;
    const updated = await api<SessionView>(
      "PUT",
      `/api/ui/universes/${universeId}/sessions/${sessionId}/config`,
      { config, expectedConfigRevision: current.configRevision },
    );
    queryClient.setQueryData(["session", universeId, sessionId], updated);
  };

  const cancelRun = async (runId: string) => {
    if (!canStop) return null;
    setSendError(null);
    try {
      return await api<SessionRunCancelled>(
        "POST",
        `/api/ui/universes/${universeId}/sessions/${sessionId}/runs/${runId}/cancel`,
        {},
      );
    } catch (error) {
      setSendError(error instanceof Error ? error.message : String(error));
      return null;
    }
  };

  const stop = async () => {
    // Stop the run the engine is executing; if only queued runs exist
    // (the active one just ended), stop the next one instead so the queue
    // does not start behind the reader's back.
    const target =
      steerTargetRunId ?? queuedRuns[0]?.runId ?? resolvedPending.find((m) => m.runId)?.runId;
    if (!target) {
      return;
    }
    if (queueActions.current.has(target)) return;
    if (steerTargetRunId === target) {
      setStoppingRunId(target);
    } else {
      setCancellingQueued((prev) => new Set(prev).add(target));
    }
    const response = await cancelRun(target);
    if (!response) {
      setStoppingRunId((current) => (current === target ? null : current));
      setCancellingQueued((prev) => {
        const next = new Set(prev);
        next.delete(target);
        return next;
      });
      return;
    }
    if (response.run.status === "cancelled") {
      setStoppingRunId((current) => (current === target ? null : current));
    }
    void session.refetch();
  };

  const cancelQueued = async (runId: string) => {
    if (queueActions.current.has(runId)) return;
    queueActions.current.add(runId);
    setCancellingQueued((prev) => new Set(prev).add(runId));
    const response = await cancelRun(runId);
    queueActions.current.delete(runId);
    if (!response) {
      setCancellingQueued((prev) => {
        const next = new Set(prev);
        next.delete(runId);
        return next;
      });
      return;
    }
    if (response.run.status === "cancelled" && response.run.startedAtMs == null) {
      const sent = resolvedPending.find(item => item.runId === runId);
      if (sent) updateSubmission({ type: "withdrawn", id: sent.id });
    }
    void session.refetch();
  };

  const steerQueued = async (runId: string) => {
    const target = steerTargetRunId;
    if (!canSteer || !canStop || closed || (controlledGate && !directInput)
      || !target || target === runId || queueActions.current.size > 0) return;
    queueActions.current.add(runId);
    setSteeringQueued(runId);
    setSendError(null);
    let message: ComposerMessage | undefined;
    let cancellationAttempted = false;
    try {
      const run = await api<RunView>("GET", `/api/ui/universes/${universeId}/sessions/${sessionId}/runs/${runId}`);
      if (run.status !== "queued") throw new Error("This message is no longer queued.");
      message = await queuedMessage(run, loadFullText);
      if (currentScope.current !== submissionScope) return;
      if (queueSteerTarget.current !== target) {
        throw new Error("The active run is no longer available for steering. The message is still queued.");
      }
      storeQueuedRecovery(submissionScope, runId, {
        id: runId, scope: submissionScope, message,
        error: "Conversion was interrupted. Check the queue and conversation before sending this saved message again.",
      });
      cancellationAttempted = true;
      const cancelled = await api<SessionRunCancelled>(
        "POST", `/api/ui/universes/${universeId}/sessions/${sessionId}/runs/${runId}/cancel`, {},
      );
      if (cancelled.run.status !== "cancelled" || cancelled.run.startedAtMs != null) {
        throw new Error("The queued message started before it could be converted. Steering was not sent.");
      }
      if (currentScope.current === submissionScope) {
        const sent = resolvedPending.find(item => item.runId === runId);
        if (sent) updateSubmission({ type: "withdrawn", id: sent.id });
        reconcileRuns([{ id: runId, status: "cancelled", acceptedAtMs: 0, source: { type: "input" } }]);
      }
      // Keep the original target even if the tail reports a different active run.
      const result = await steer(message, target);
      if (result.ok) {
        dismissRecoveredMessage(submissionScope, runId);
      } else if (steeringWasNotSubmitted(result.error)) {
        const recovery = {
          id: runId, scope: submissionScope, message,
          error: "Steering was not sent. The follow-up could not be confirmed. Use Queue again to retry.",
        };
        storeQueuedRecovery(submissionScope, runId, recovery);
        if (await send(message, "queue", queuedRecoverySubmissionId(runId))) {
          dismissRecoveredMessage(submissionScope, runId);
          if (currentScope.current === submissionScope) setNotices((prev) => [...prev, {
            id: queuedRecoverySubmissionId(runId),
            text: "Steering was unavailable. Sent your message as a follow-up.",
          }]);
        } else {
          recoverQueuedMessage(recovery);
        }
      } else {
        if (currentScope.current === submissionScope) {
          setSendError(result.error instanceof Error ? result.error.message : String(result.error));
        }
        recoverQueuedMessage({
          id: runId, scope: submissionScope, message,
          error: "Removed from the queue, but steering could not be confirmed. Check the conversation before sending again.",
        });
      }
    } catch (error) {
      const detail = error instanceof Error ? error.message : String(error);
      if (currentScope.current === submissionScope) setSendError(detail);
      if (message && cancellationAttempted) {
        recoverQueuedMessage({
          id: runId, scope: submissionScope, message,
          error: `${detail} Steering was not sent. Check the queue and conversation before sending again.`,
        });
      }
    } finally {
      queueActions.current.delete(runId);
      setSteeringQueued((current) => current === runId ? null : current);
      void session.refetch();
    }
  };

  /// "Edit and resend" on a message no model received: its run's recorded
  /// input goes back into the composer. A composer that holds a draft keeps
  /// it; the action is disabled while it does, and says so if a draft
  /// appeared while the input was being read.
  const composer = useRef<ComposerHandle>(null);
  const [composerHoldsDraft, setComposerHoldsDraft] = useState(false);
  const [refillingRunId, setRefillingRunId] = useState<string | null>(null);
  const refilling = useRef(false);
  const editUndelivered = async (runId: string) => {
    if (refilling.current) return;
    refilling.current = true;
    setRefillingRunId(runId);
    setSendError(null);
    try {
      const run = await api<RunView>("GET", `/api/ui/universes/${universeId}/sessions/${sessionId}/runs/${runId}`);
      const message = await undeliveredMessage(run, loadFullText);
      if (currentScope.current !== submissionScope) return;
      if (!composer.current?.refill(message)) setSendError(COMPOSER_HOLDS_DRAFT);
    } catch (error) {
      if (currentScope.current === submissionScope) setSendError(error instanceof Error ? error.message : String(error));
    } finally {
      refilling.current = false;
      if (currentScope.current === submissionScope) setRefillingRunId(null);
    }
  };
  const editUndeliveredRef = useRef(editUndelivered);
  editUndeliveredRef.current = editUndelivered;
  const onResend = useCallback((runId: string) => void editUndeliveredRef.current(runId), []);
  const undeliveredResend = useMemo<UndeliveredResend | null>(() => sendingOff ? null : {
    onResend,
    loadingRunId: refillingRunId,
    ...(composerHoldsDraft ? { blockedReason: COMPOSER_HOLDS_DRAFT } : {}),
  }, [sendingOff, onResend, refillingRunId, composerHoldsDraft]);

  const recoverQueuedMessage = (recovery: QueuedMessageRecovery) => {
    storeQueuedRecovery(recovery.scope, recovery.id, recovery);
    setRecoveredMessages((prev) => [
      ...prev.filter((item) => item.scope !== recovery.scope || item.id !== recovery.id), recovery,
    ]);
  };

  const dismissRecoveredMessage = (scope: string, id: string) => {
    storeQueuedRecovery(scope, id);
    setRecoveredMessages((prev) => prev.filter((item) => item.scope !== scope || item.id !== id));
  };

  const requeueRecovered = async (id: string, message: ComposerMessage) => {
    if (queueActions.current.has(id)) return;
    queueActions.current.add(id);
    setRecoveredMessages((prev) => prev.map((item) => item.id === id ? { ...item, sending: true } : item));
    const sent = await send(message, "queue", queuedRecoverySubmissionId(id));
    if (sent) dismissRecoveredMessage(submissionScope, id);
    else setRecoveredMessages((prev) => prev.map((item) => item.id === id ? { ...item, sending: false } : item));
    queueActions.current.delete(id);
  };

  const respondToInteraction = async (
    interactionId: string,
    action: InteractionAction,
    values?: InteractionValues,
  ) => {
    if (!canControl) return;
    setInteractionError(null);
    setResponding({ interactionId, action });
    try {
      const response = await api<SessionInteractionsResponded>(
        "POST",
        `/api/ui/universes/${universeId}/sessions/${sessionId}/interactions/respond`,
        { responses: [{ interactionId, action, ...(values ? { values } : {}) }] },
      );
      const result = response.results[0];
      if (!result || result.status === "failed") {
        throw new Error(result?.failure?.message ?? "The response was not accepted");
      }
      if (result.status === "pending") {
        setInteractionError({ interactionId, message: "The session is busy, so this response has not applied yet. It can still apply." });
      } else {
        setRespondedLocally((current) => new Map(current).set(interactionId, {
          action, ...(values ? { values } : {}), atMs: Date.now(),
        }));
        // Settled: drop the card now rather than after the refetch.
        const settled = (list?: InteractionView[]) => list?.filter((item) => item.interactionId !== interactionId);
        queryClient.setQueryData<SessionView>(
          ["session", universeId, sessionId],
          (current) => current
            ? {
                ...current,
                pendingInteractions: settled(current.pendingInteractions),
                runs: current.runs?.map((run) => ({ ...run, pendingInteractions: settled(run.pendingInteractions) })),
                activeRun: current.activeRun
                  ? { ...current.activeRun, pendingInteractions: settled(current.activeRun.pendingInteractions) }
                  : current.activeRun,
              }
            : current,
        );
      }
    } catch (error) {
      setInteractionError({
        interactionId,
        message: error instanceof Error ? error.message : String(error),
      });
    } finally {
      setResponding(null);
      // A settled, expired or answered-elsewhere interaction leaves the list.
      void session.refetch();
    }
  };

  const respondRef = useRef(respondToInteraction);
  respondRef.current = respondToInteraction;
  const onRespond = useCallback(
    (interactionId: string, action: InteractionAction, values?: InteractionValues) =>
      void respondRef.current(interactionId, action, values),
    [],
  );
  const responder = useMemo<InteractionResponder>(() => ({
    ...(canControl ? { onRespond } : {}),
    responding,
    error: interactionError,
    responded: respondedLocally,
  }), [canControl, onRespond, responding, interactionError, respondedLocally]);
  // Questions are rows in the transcript where they were asked. The foot
  // keeps approvals, and questions asked before the loaded history.
  const questionsInTranscript = useMemo(
    () => new Set(entries.flatMap((entry) => entry.kind === "question" ? [entry.key] : [])),
    [entries],
  );
  const tailInteractions = pendingInteractions.filter((interaction) =>
    interaction.kind === "approval" || !questionsInTranscript.has(questionKey(interaction.interactionId)));
  const openQuestions = pendingInteractions.filter((interaction) =>
    interaction.kind === "input" && !respondedLocally.has(interaction.interactionId));
  const firstOpenQuestion = openQuestions[0];
  const openQuestionTarget = firstOpenQuestion ? {
    interactionId: firstOpenQuestion.interactionId,
    messageId: sectionHolding(displaySections, questionKey(firstOpenQuestion.interactionId)) ?? "interactions",
  } : null;

  const closeSession = useMutation({
    meta: { blocking: true },
    mutationFn: () =>
      api<SessionView>(
        "POST",
        `/api/ui/universes/${universeId}/sessions/${sessionId}/close`,
        { force: true },
      ),
    onSuccess: async (closedSession) => {
      setCloseOpen(false);
      queryClient.setQueryData(
        ["session", universeId, sessionId],
        closedSession,
      );
      await queryClient.invalidateQueries({ queryKey: ["sessions", universeId] });
    },
    onError: (error) => setCloseError(error.message),
  });

  const restartSession = useMutation({
    meta: { blocking: true },
    mutationFn: () =>
      api<SessionView>(
        "POST",
        `/api/ui/universes/${universeId}/sessions/${sessionId}/restart`,
        {},
      ),
    onSuccess: async (restarted) => {
      queryClient.setQueryData(["session", universeId, sessionId], restarted);
      await queryClient.invalidateQueries({ queryKey: ["sessions", universeId] });
    },
  });

  const onSessionDeleted = async () => {
    setDeleteOpen(false);
    queryClient.setQueriesData<InfiniteData<SessionListPage>>(
      { queryKey: ["sessions", universeId] },
      (current) => current
        ? {
            ...current,
            pages: current.pages.map((page) => ({
              ...page,
              sessions: page.sessions.filter((candidate) => candidate.id !== sessionId),
            })),
          }
        : current,
    );
    if (onGone) onGone();
    else navigate(backTo);
    await queryClient.invalidateQueries({ queryKey: ["sessions", universeId] });
  };

  return (
    <>
      <ProviderReadinessBanner universeId={universeId} handle={handle} model={modelFromConfig(session.data?.config)} enabled={coreConfigAvailable} />
      {session.data?.executionFailure && (
        <div role="alert" className="flex items-center gap-3 border-b bg-destructive/10 px-4 py-2 text-sm text-destructive">
          <span className="min-w-0 flex-1">
            {EXECUTION_FAILURE_TEXT[session.data.executionFailure]} Its history is intact, but nothing is running and new messages will fail.
            {restartSession.error && ` Restart failed: ${restartSession.error.message}`}
          </span>
          {canConfigureCore && (
            <Button
              size="sm"
              variant="outline"
              className="shrink-0"
              disabled={restartSession.isPending}
              onClick={() => restartSession.mutate()}
            >
              {restartSession.isPending ? "Restarting…" : "Restart"}
            </Button>
          )}
        </div>
      )}
      {embedded && embeddedHeader && (
        // As the page's header, for a session inside another page: what is
        // open, its state and what it can reach, then its ⋯.
        <DetailHeader
          title={embeddedHeader.title}
          titleClassName="overflow-visible"
          tags={meta.length > 0 && (
            <MetaToolbar
              items={meta.filter((item) => item.key !== SESSION_META.controller)}
              place="header"
              full
              label="Conversation details"
              className="grow"
            />
          )}
          tools={embeddedHeader.actions ? [{ kind: "custom", key: "conversation", node: embeddedHeader.actions }] : []}
        />
      )}
      {!embedded && (
        <>
        {/* Left is state: what it is, who sees it, who drives it, what it is
            doing. Right is action, all of it behind ⋯. */}
        <DetailHeader
          back={{ to: backTo, label: "Back to sessions" }}
          title={title}
          tags={meta.length > 0 && <MetaToolbar items={meta} place="header" full label="Session details" className="grow" />}
          tools={[
            // A tool for those who can change the settings; readers open them
            // read-only from the ⋯ menu.
            ...(canConfigure
              ? [{ key: "settings", label: "Session settings", icon: <ConfigureIcon />, onSelect: () => setSettingsOpen(true) }]
              : []),
            { kind: "custom",
            key: "session",
            node: <SessionActionsMenu
              sessionId={sessionId}
              metadata={session.data?.metadata}
              open={owningBotHref ? { label: "Open in bot", href: owningBotHref, icon: <BotIcon /> } : undefined}
              onSettings={canViewSettings ? () => setSettingsOpen(true) : undefined}
              onRename={canRename ? () => setRenameOpen(true) : undefined}
              onCompact={coreSession && canControl && session.data && !closed ? compaction.compact : undefined}
              compactionLabel={compaction.label}
              onShare={canShare ? () => setShareOpen(true) : undefined}
              onUnshare={canUnshare ? () => setUnshareOpen(true) : undefined}
              lifecycle={((!controlled || permissions.can("administer")) && canClose && !closed) || (canDelete && closed) ? (
                closed ? (
                  <DropdownMenuItem
                    variant="destructive"
                    onClick={() => setDeleteOpen(true)}
                  >
                    <DeleteIcon /> Delete session…
                  </DropdownMenuItem>
                ) : (
                  <DropdownMenuItem
                    variant="destructive"
                    onClick={() => {
                      setCloseError(null);
                      setCloseOpen(true);
                    }}
                  >
                    <SessionCloseIcon /> {runActive ? "Force close session…" : "Close session…"}
                  </DropdownMenuItem>
                )
              ) : undefined}
            />,
          }]}
        />

        <ShareSessionDialog
          universeId={universeId}
          sessionId={sessionId}
          open={shareOpen && canShare}
          onOpenChange={setShareOpen}
        />

        <UnshareSessionDialog
          universeId={universeId}
          sessionId={sessionId}
          open={unshareOpen && canUnshare}
          onOpenChange={setUnshareOpen}
        />

        <RenameSessionDialog
          universeId={universeId}
          sessionId={sessionId}
          currentName={session.data?.displayName}
          open={renameOpen && canRename}
          onOpenChange={setRenameOpen}
        />

        <AlertDialog
          open={closeOpen && canClose}
          onOpenChange={(open) => {
            setCloseOpen(open);
            if (open) setCloseError(null);
          }}
        >
          <AlertDialogContent>
            <AlertDialogHeader>
              <AlertDialogTitle>
                {runActive ? "Force close this session?" : "Close this session?"}
              </AlertDialogTitle>
              <AlertDialogDescription>
                {runActive
                  ? "This cancels active and queued work, then permanently closes the session. Recovery of a stuck workflow can take up to about 90 seconds while the engine terminates it and reconciles the session. The history remains available, but the session cannot be reopened."
                  : "This permanently closes the session. It remains in the session list so its history can be inspected, but it cannot be reopened."}
              </AlertDialogDescription>
            </AlertDialogHeader>
            {closeSession.isPending && (
              <p className="text-sm text-muted-foreground">
                Force close is running in the background. You can hide this dialog and
                continue using the app.
              </p>
            )}
            {closeError && <p className="text-sm text-destructive">{closeError}</p>}
            <AlertDialogFooter>
              <AlertDialogCancel>
                {closeSession.isPending ? "Hide" : "Cancel"}
              </AlertDialogCancel>
              <AlertDialogAction
                className="bg-destructive text-white hover:bg-destructive/90"
                disabled={closeSession.isPending}
                onClick={() => closeSession.mutate()}
              >
                {closeSession.isPending
                  ? "Force-closing…"
                  : runActive
                    ? "Force close session"
                    : "Close session"}
              </AlertDialogAction>
            </AlertDialogFooter>
          </AlertDialogContent>
        </AlertDialog>

        {deleteOpen && <DeleteSessionDialog
          key={`${universeId}:${sessionId}`}
          universeId={universeId}
          sessionId={sessionId}
          onCancel={() => setDeleteOpen(false)}
          onDeleted={onSessionDeleted}
        />}
        </>
      )}
      {showStrip && (
        <div className="shrink-0 border-b bg-muted/30">
          <div className="mx-auto w-full max-w-5xl px-4 py-1.5 md:px-8">
            {/* Embedded in its bot's page, a session need not name the bot. */}
            <MetaToolbar
              items={embedded ? meta.filter((item) => item.key !== SESSION_META.controller) : meta}
              place="strip"
              label="Session details"
            />
          </div>
        </div>
      )}
      <TranscriptLinksContext.Provider value={transcriptLinks}>
      <InteractionResponseContext.Provider value={responder}>
      <UndeliveredResendContext.Provider value={undeliveredResend}>
      <MessageScrollerProvider key={`${universeId}/${sessionId}`} autoScroll defaultScrollPosition="end">
        <TranscriptMotionProvider sections={displaySections} ready={tail.phase === "live"} historyRevision={tail.historyRevision}>
        <MessageScroller className="min-h-0 flex-1">
          <MessageScrollerViewport preserveScrollOnPrepend>
            <SessionHistoryLoader tail={tail} />
            <MessageScrollerContent className="mx-auto w-full max-w-5xl cursor-select gap-3 px-4 py-6 md:px-8">
              {tail.phase === "loading" && entries.length === 0 && !tail.error && (
                <LoadingNote />
              )}
              {tail.error && entries.length === 0 && (
                <ReadError error={tail.error} transient={tail.errorIsTransient} retrying loading graceMs={10_000} />
              )}
              {tail.phase === "live" &&
                entries.length === 0 &&
                pendingInTranscript.length === 0 && (
                  <SessionWelcome
                    state={closed ? "closed" : !canControl ? "readOnly" : controlledGate && !directInput ? "controlled" : "open"}
                    unshared={owner && session.data?.access.visibility === "restricted" && !session.data?.origin}
                  />
                )}
              {displaySections.map((section) => (
                <MessageScrollerItem key={section.key} messageId={section.key}>
                  {section.kind === "run" ? (
                    <RunSectionView
                      section={section}
                      activeRun={activeRun}
                      loadFullText={loadFullText}
                      showRunStatistics={showRunStatistics}
                      collapseCompletedRuns={collapseCompletedRuns}
                    />
                  ) : section.kind === "system" ? (
                    <SystemChips entries={section.entries} />
                  ) : (
                    <TranscriptEntryView entry={section.entry} loadFullText={loadFullText} />
                  )}
                </MessageScrollerItem>
              ))}
              {repair && (
                <MessageScrollerItem messageId={`context-repair-${repair.run.id}`}>
                  <ContextRepairCard
                    key={repair.run.id}
                    universeId={universeId}
                    sessionId={sessionId}
                    run={repair.run}
                    targets={repair.targets}
                  />
                </MessageScrollerItem>
              )}
              {[...notices, ...submissionView.notices].map((notice) => (
                <MessageScrollerItem key={notice.id} messageId={notice.id}>
                  <TranscriptEntryView
                    entry={{ kind: "marker", key: notice.id, text: notice.text, tone: "muted" }}
                  />
                </MessageScrollerItem>
              ))}
              {compaction.error && (
                <MessageScrollerItem messageId="compaction-request-error">
                  <TranscriptEntryView entry={{
                    kind: "marker", key: "compaction-request-error",
                    text: `Compaction failed: ${compaction.error}`, tone: "error",
                  }} />
                </MessageScrollerItem>
              )}
              {tailInteractions.length > 0 && (
                <MessageScrollerItem messageId="interactions">
                  <InteractionCards interactions={tailInteractions} />
                </MessageScrollerItem>
              )}
              {tail.error && entries.length > 0 && (
                <ReadError error={tail.error} transient={tail.errorIsTransient} retrying graceMs={10_000} className="text-center text-xs" />
              )}
            </MessageScrollerContent>
          </MessageScrollerViewport>
          <MessageScrollerButton />
        </MessageScroller>
        <OpenQuestionsPill count={openQuestions.length} target={openQuestionTarget} />
        <SessionScrollFollower
          followRequest={followRequest}
          ready={tail.phase === "live"}
          historyRevision={tail.historyRevision}
          entries={entries}
          pending={pendingInTranscript}
          activeRun={activeRun}
        />
        </TranscriptMotionProvider>
      </MessageScrollerProvider>
      </UndeliveredResendContext.Provider>
      </InteractionResponseContext.Provider>
      </TranscriptLinksContext.Provider>
      {!closed && (
        <QueuedRunsBar
          items={queuedItems}
          onCancel={canStop ? (runId) => void cancelQueued(runId) : undefined}
          onSteer={supportsSteering && canControl && canStop && (!controlledGate || directInput) ? (runId) => void steerQueued(runId) : undefined}
          canSteer={canSteer && steeringQueued === null}
        />
      )}
      {recoveredMessages.filter((item) => item.scope === submissionScope).map((item) => (
        <div key={item.id} className="shrink-0 border-t bg-muted/40 px-4 py-2" role="alert">
          <div className="mx-auto flex w-full max-w-5xl flex-col gap-2 text-sm md:px-4">
            <p>{item.error}</p>
            <details>
              <summary className="cursor-action text-xs">Saved message</summary>
              <p className="max-h-40 overflow-auto whitespace-pre-wrap">{item.message.text}</p>
              {item.message.attachments.map((attachment) => <p key={attachment.blobRef}>{attachment.name}</p>)}
            </details>
            <div className="flex gap-2">
              <Button size="xs" variant="outline"
                disabled={item.sending || sendingOff}
                onClick={() => void requeueRecovered(item.id, item.message)}>Queue again</Button>
              <Button size="xs" variant="ghost" disabled={item.sending}
                onClick={() => dismissRecoveredMessage(item.scope, item.id)}>Dismiss</Button>
            </div>
          </div>
        </div>
      ))}
      <SessionComposer
        ref={composer}
        onDraftChange={setComposerHoldsDraft}
        dictation={{ ...dictation, settingsHref: `/u/${handle}/models` }}
        key={sessionDraftKey(universeId, sessionId)}
        draftKey={sessionDraftKey(universeId, sessionId)}
        runActive={runActive}
        canSteer={canSteer}
        steeringUnavailableReason={supportsSteering ? undefined : "This agent hasn’t advertised support for steering an active run."}
        stopping={stopping}
        canStop={canStop && !closed}
        disabled={sendingOff}
        disabledReason={!canControl
          ? "You have read-only access to this session."
          : controlledGate && !directInput
          ? `Managed by ${managerLabel} — flip Direct input to message this session anyway.`
          : undefined}
        banner={canControl && controlledGate && !closed ? (
          <div className="flex min-w-0 items-center gap-2 pb-2 text-xs">
            <Switch
              className="shrink-0"
              checked={directInput}
              onCheckedChange={setDirectInput}
              aria-label="Direct input"
            />
            <span className="shrink-0 font-medium">Direct input</span>
            <span
              className={`min-w-0 truncate ${directInput ? "text-foreground" : "text-muted-foreground"}`}
              title={directInput
                ? `Direct input bypasses ${managerLabel}'s ingress: messages are not tracked as events, skip its budget and delivery policies, and may interleave with its deliveries.`
                : `Managed by ${managerLabel} — flip Direct input to message this session anyway.`}
            >
              {directInput
                ? `Bypasses ${managerLabel}'s ingress: messages are not tracked as events, skip its budget and delivery policies, and may interleave with its deliveries.`
                : `Managed by ${managerLabel} — flip to message this session anyway.`}
            </span>
          </div>
        ) : undefined}
        attachments={coreSession ? { universeId, apiKind: sessionRoute?.apiKind, inputTypes: sessionModel?.inputTypes ?? undefined, modelLabel: sessionModel?.displayName ?? sessionRoute?.model } : undefined}
        externalSettings={session.data?.engine === "external" && !closed && canConfigure ? {
          universeId, sessionId, idle: externalAgentSettingsIdle(session.data, runActive),
          onOpenSettings: () => setSettingsOpen(true),
        } : undefined}
        model={canChooseModel && session.data?.config ? {
          config: session.data.config,
          models: modelDiscovery.data?.models,
          apiKinds: modelDiscovery.data?.apiKinds,
          canSaveDefault: !closed,
          onSaveDefault: saveModelDefault,
        } : undefined}
        error={sendError}
        onDismissError={() => setSendError(null)}
        onSend={(message, mode) => void send(message, mode)}
        onStop={() => void stop()}
      />
      {canViewSettings && (!embedded || !coreSession) && (
        <SessionSettingsDialog
          universeId={universeId}
          sessionId={sessionId}
          session={session.data}
          runActive={runActive}
          open={settingsOpen}
          onOpenChange={(open) => {
            setSettingsOpen(open);
            if (open) void session.refetch();
          }}
        />
      )}
    </>
  );
}

/// Why "Edit and resend" is unavailable while the composer holds a draft.
const COMPOSER_HOLDS_DRAFT = "Send or clear the message in the composer first.";

/// The attachment fields the message routes accept.
function wireAttachment({ blobRef, mime, kind, name }: SentAttachment) {
  return { blobRef, mime, kind, name };
}

/// Attachments as transcript media for the optimistic echo, previewed from
/// the picked files until the stored entries arrive.
function echoMedia(attachments: SentAttachment[]): TranscriptMedia[] | undefined {
  if (!attachments.length) return undefined;
  return attachments.map((attachment) => ({
    handle: mediaHandleFor(attachment.blobRef),
    blobRef: attachment.blobRef,
    mime: attachment.mime,
    kind: attachment.kind,
    name: attachment.name,
    ...(attachment.previewUrl ? { localUrl: attachment.previewUrl } : {}),
  }));
}

function attachmentSummary(media: TranscriptMedia[] | undefined): string {
  const count = media?.length ?? 0;
  if (count === 1) return media![0]!.name ?? "1 attachment";
  return count ? `${count} attachments` : "";
}

/// Text for a queued run: from the authoritative session view when it has
/// been refetched, else from the optimistic send that produced it.
function queuedRunText(
  runId: string,
  runs: SessionRunView[] | undefined,
  pending: LocalSubmission[],
): string {
  const run = runs?.find((candidate) => String(candidate.id) === runId);
  if (run?.source.type === "input") {
    const text = run.source.preview?.trim();
    if (text) {
      return text;
    }
  }
  const sent = pending.find((message) => message.runId === runId);
  return sent?.text || attachmentSummary(sent?.media) || "(queued message)";
}

/// The section a transcript entry is drawn in, for scrolling to it.
function sectionHolding(sections: TranscriptSection[], key: string): string | undefined {
  return sections.find((section) => section.kind === "run"
    ? section.work.some((entry) => entry.key === key) || section.questions?.some((entry) => entry.key === key)
    : section.kind === "entry" && section.entry.key === key)?.key;
}

/// Above the composer while questions wait for an answer: takes the reader
/// to the first one, wherever it was asked.
function OpenQuestionsPill({ count, target }: {
  count: number;
  target: { interactionId: string; messageId: string } | null;
}) {
  const { scrollToMessage } = useMessageScroller();
  if (count === 0 || !target) return null;
  const show = () => {
    // Leaves bottom-following first, so the transcript stays where it lands.
    scrollToMessage(target.messageId, { align: "nearest", behavior: "instant" });
    requestAnimationFrame(() => {
      document.querySelector(`[data-question-row="${CSS.escape(target.interactionId)}"]`)
        ?.scrollIntoView?.({ block: "center", behavior: "smooth" });
    });
  };
  return (
    <div className="flex shrink-0 justify-center px-4 pt-1.5">
      <Button variant="outline" size="xs" className="rounded-full" onClick={show}>
        <QuestionIcon />
        {count === 1 ? "1 open question" : `${count} open questions`}
      </Button>
    </div>
  );
}

function SessionScrollFollower({
  followRequest,
  ready,
  entries,
  pending,
  activeRun,
  historyRevision,
}: {
  followRequest: number;
  ready: boolean;
  entries: TranscriptEntry[];
  pending: { id: string; text: string }[];
  activeRun: ActiveRun | null;
  historyRevision: number;
}) {
  const { scrollToEnd } = useMessageScroller();
  const scrollable = useMessageScrollerScrollable();
  const initialized = useRef(false);
  const followedRequest = useRef(0);
  const followedHistory = useRef(historyRevision);

  useLayoutEffect(() => {
    if (followRequest !== followedRequest.current) {
      followedRequest.current = followRequest;
      // With autoScroll enabled, scrollToEnd also switches the scroller
      // from manual reading back to following-bottom, including during catch-up.
      scrollToEnd({ behavior: "auto" });
    }
    if (!ready) {
      return;
    }
    if (followedHistory.current !== historyRevision) {
      followedHistory.current = historyRevision;
      return;
    }

    // On open, always start at the latest message. After that, append only
    // follows when the viewport was already at its end before this render;
    // a reader who scrolled up keeps their position.
    if (!initialized.current || !scrollable.end) {
      initialized.current = true;
      scrollToEnd({ behavior: "auto" });
    }
  }, [followRequest, ready, entries, pending, activeRun, historyRevision, scrollable.end, scrollToEnd]);

  return null;
}

/// Sub-agent lineage strip: where this session came from and the
/// children it delegated to. Children are re-read whenever the run revision
/// moves, since delegations appear and close mid-run.
function relativeTime(ms: number): string {
  const delta = Date.now() - ms;
  if (delta < 60_000) return "now";
  if (delta < 3_600_000) return `${Math.floor(delta / 60_000)}m`;
  if (delta < 86_400_000) return `${Math.floor(delta / 3_600_000)}h`;
  return `${Math.floor(delta / 86_400_000)}d`;
}

/// An empty session: an invitation to whoever can write to it, a plain note
/// to anyone who cannot.
function SessionWelcome({
  state,
  unshared,
}: {
  state: "open" | "closed" | "readOnly" | "controlled";
  unshared: boolean;
}) {
  const [title, body] = {
    open: [
      "What should we work on?",
      "Ask a question or hand over a task. The agent works through it here, step by step, and you can steer it while it runs.",
    ],
    controlled: [
      "Nothing here yet",
      "This session is driven by its manager; its work will appear here.",
    ],
    readOnly: ["Nothing here yet", "Messages and the agent's work will appear here."],
    closed: ["This session is closed", "It ended before anything was said."],
  }[state];
  return (
    <div className="flex min-h-[45vh] flex-col items-center justify-center gap-3 px-4 text-center">
      <SessionIcon className="size-10 text-muted-foreground/50" />
      <h2 className="text-lg font-medium tracking-tight">{title}</h2>
      <p className="max-w-md text-sm text-muted-foreground">{body}</p>
      {unshared && state === "open" && (
        <p className="max-w-md text-xs text-muted-foreground">
          Only you and the universe's admins see this session until you share it.
        </p>
      )}
    </div>
  );
}
