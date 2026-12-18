import { useWatchConnected } from "@/lib/universe-watch";
import { DeleteSessionDialog } from "@/components/session/delete-session-dialog";
import { useSessionCompaction } from "@/lib/sessions/compaction";
import { useRepairOffer } from "@/lib/sessions/context-repair";
import { useDictationAvailability } from "@/lib/use-dictation";
import { ShareSessionDialog, UnshareSessionDialog, useCanShareSession, useCanUnshareSession, useSessionOwner } from "@/components/session/sharing";
import { RenameSessionDialog } from "@/components/session/rename-session-dialog";
import { SessionTitle, UNNAMED_SESSION_TITLE } from "@/components/session/session-title";
import { SessionWelcome } from "@/components/session/session-welcome";
import { NewSessionView } from "@/components/session/new-session-view";
import { firstMessageRetry, messageBody, wireAttachment } from "@/lib/sessions/first-send";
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
import { AddIcon, BotIcon, EditIcon, ConfigureIcon, DeleteIcon, FilterIcon, LoadingIcon, QuestionIcon, RemoveIcon, SelectModeIcon, SessionCloseIcon, SessionIcon } from "@/icons";
import {
  api,
  ApiError,
  botLabel,
  type BotListResponse,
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
import { useUserPreferences } from "@/lib/user-preferences";
import { SessionSettingsDialog } from "@/components/session/session-settings-sheet";
import { SessionHistoryLoader } from "@/components/session/history-loader";
import { Input } from "@/components/ui/input";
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
import { newSessionDraftKey, sessionDraftKey } from "@/lib/sessions/draft";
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
import { ConfirmDialog } from "@/components/ui/confirm-dialog";
import { ErrorDialog, type ErrorCause } from "@/components/ui/error-dialog";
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
import { undeliveredMessage } from "@/lib/sessions/queued-message";
import { externalAgentSettingsIdle } from "@/lib/sessions/external-agent-settings";
import { controlledSessionBotId, controlledSessionOwnerLabel } from "@/lib/sessions/lifecycle-controller";
import { ProviderReadinessBanner } from "@/components/provider-readiness-banner";
import { modelFromConfig, useModelDiscovery } from "@/lib/model-defaults";
import { useActionPermissions, usePermissionIdentity, useSessionClosePermission, useSessionDeletePermission, useSessionModelPermission, useSessionRenamePermission } from "@/lib/permissions";
import { useActiveUniverse, useFeature } from "@/lib/universes";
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
  const userId = usePermissionIdentity();
  const detail = useRef<HTMLElement>(null);
  const search = new URLSearchParams(location.search);
  const creating = canCreate && search.get("new") === "session";
  if (creating) search.delete("new");
  const listSearch = search.size ? `?${search}` : "";
  const activeId = creating ? undefined : sessionId;
  useLayoutEffect(() => {
    // On phones, the composer can already be mounted behind the list.
    if (creating) detail.current?.querySelector("textarea")?.focus();
  }, [creating]);
  const universeId = universe?.role ? universe.id : undefined;
  useEffect(() => {
    if (universeId && activeId) rememberOpened(SETTINGS.lastSession(universeId), activeId);
  }, [universeId, activeId]);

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
  const lastSession = sessionId || creating ? null : settings.get(SETTINGS.lastSession(universe.id));
  if (lastSession && reopensLastOpened()) {
    return <Navigate replace to={`/u/${handle}/sessions/${lastSession}${location.search}`} />;
  }
  const base = `/u/${handle}/sessions`;
  const backTo = base + listSearch;
  search.set("new", "session");
  const newSessionHref = `${base}?${search}`;
  const newSession = () => {
    if (creating) {
      detail.current?.querySelector("textarea")?.focus();
      return;
    }
    navigate(newSessionHref);
  };
  const detailOpen = Boolean(sessionId || creating);

  return (
    <div className="flex min-h-0 min-w-0 max-w-full flex-1">
      <ListPane detailOpen={detailOpen}>
        <SessionList
          key={universe.id}
          universeId={universe.id}
          handle={handle!}
          activeId={activeId}
          onCreate={newSession}
          newSessionHref={newSessionHref}
          listSearch={listSearch.slice(1)}
        />
      </ListPane>
      <section ref={detail} className={cn("min-w-0 flex-1 flex-col", detailOpen ? "flex" : "hidden md:flex")}>
        {activeId ? (
          <SessionDetail
            key={sessionDraftKey(universe.id, activeId)}
            universeId={universe.id}
            handle={handle!}
            sessionId={activeId}
            backTo={backTo}
            sessionHref={(target) => `/u/${handle}/sessions/${target}${listSearch}`}
            onGone={() => {
              forgetOpened(SETTINGS.lastSession(universe.id), activeId);
              navigate(backTo, { replace: true });
            }}
          />
        ) : canCreate && userId ? (
          <NewSessionView
            key={newSessionDraftKey(universe.id, userId)}
            visible={creating || reopensLastOpened()}
            universeId={universe.id}
            userId={userId}
            handle={handle!}
            backTo={backTo}
            onCreated={(id) => navigate(`${base}/${id}${listSearch}`, { replace: creating })}
          />
        ) : (
          <DetailPrompt icon={<SessionIcon className="size-10 text-muted-foreground/60" />}>
            Pick a session.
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
  onCreate,
  newSessionHref,
  listSearch,
}: {
  onCreate: () => void;
  newSessionHref: string;
  listSearch: string;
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
  const [selecting, setSelecting] = useState(false);
  const [selectingAll, setSelectingAll] = useState(false);
  const [selected, setSelected] = useState<Set<string>>(() => new Set());
  const [bulkNotice, setBulkNotice] = useState<{ message: string; failures?: ErrorCause[] } | null>(null);
  const [showFailures, setShowFailures] = useState(false);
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
      setBulkNotice({ message: error instanceof Error ? error.message : "Could not load all matching sessions." });
    } finally {
      setSelectingAll(false);
    }
  };

  /// The API has no bulk operation by design: the filtered list is the
  /// primitive and the client loops, a few requests at a time.
  const bulk = useMutation({
    meta: { blocking: true },
    onMutate: () => setBulkNotice(null),
    mutationFn: async ({ action, targets }: { action: "close" | "delete"; targets: SessionSummary[] }) => {
      const actionName = action === "close" ? "closeSession" : "deleteSession";
      if (!permissions.can(actionName)) throw new Error("Session permissions changed. Review the selection.");
      const results = await runBatched(targets, 6, ({ id }): Promise<unknown> =>
        action === "close"
          ? api<SessionView>(
              "POST",
              `/api/ui/universes/${universeId}/sessions/${id}/close`,
              { force: true },
            )
          : api<SessionSummary>("DELETE", `/api/ui/universes/${universeId}/sessions/${id}`),
      );
      // Keep the names from the selection. A refresh can remove or rename rows mid-operation.
      const failures: ErrorCause[] = [];
      results.forEach((result, i) => {
        if (result.status === "rejected") {
          const session = targets[i]!;
          failures.push({
            label: sessionName(session),
            hint: session.id,
            message: result.reason instanceof Error ? result.reason.message : "Request failed.",
          });
        }
      });
      return { action, done: targets.length - failures.length, failures };
    },
    onSuccess: ({ action, done, failures }) => {
      const verb = action === "close" ? "Closed" : "Deleted";
      setBulkNotice({
        message: `${verb} ${done} ${done === 1 ? "session" : "sessions"}${failures.length ? `, ${failures.length} failed` : ""}.`,
        failures,
      });
      exitSelecting();
    },
    onError: (error) => setBulkNotice({ message: error.message }),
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
                    className={cn("relative", activeFilterCount > 0 ? "text-primary" : "text-muted-foreground")}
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
              className="text-muted-foreground"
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
              onClick={onCreate}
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
        onConfirm={() => bulk.mutate({ action: "close", targets: selectedOpen })}
      />
      <BulkActionDialog
        action="delete"
        count={selectedClosed.length}
        open={confirming === "delete"}
        onOpenChange={(open) => setConfirming(open ? "delete" : null)}
        onConfirm={() => bulk.mutate({ action: "delete", targets: selectedClosed })}
      />
      {bulkNotice && (
        <ListPaneToolbar className="py-1.5 text-muted-foreground">
          {bulk.isPending && <LoadingIcon className="size-3 animate-spin" />}
          <span role="status">{bulkNotice.message}</span>
          {!!bulkNotice.failures?.length && (
            <button type="button" className="text-primary hover:underline" onClick={() => setShowFailures(true)}>
              View failures
            </button>
          )}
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
      <ErrorDialog
        open={showFailures}
        onOpenChange={setShowFailures}
        title="Some session actions failed"
        message={bulkNotice?.message}
        causesLabel="Failed sessions"
        causes={bulkNotice?.failures ?? []}
      />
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
          {canCreate && !activeId && !selecting && sessions.length > 0 && (
            <ListRow
              active
              to={newSessionHref}
              title={UNNAMED_SESSION_TITLE}
              meta="Draft"
              indicator={<EditIcon className="size-3.5 text-muted-foreground" />}
              itemProps={{ className: "hidden md:block" }}
              entryProps={{ onClick: (event) => {
                if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
                event.preventDefault();
                onCreate();
              } }}
            />
          )}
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
  const label = `${verb} ${count} ${noun}`;
  // The batch continues in the list. Its notice reports partial successes.
  return (
    <ConfirmDialog
      open={open}
      onOpenChange={onOpenChange}
      title={`${label}?`}
      description={action === "close"
        ? "Each permitted open session is force-closed in turn. Active and queued work is cancelled and the session cannot be reopened. Other selected sessions are left alone."
        : "Each permitted closed session disappears for all universe members. History is retained. Other selected sessions are left alone."}
      confirmLabel={label}
      confirmDisabled={count === 0}
      onConfirm={onConfirm}
    />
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
      title={<SessionTitle name={session.displayName} />}
      // A closed session's title fades to its second line's colour.
      muted={session.lifecycleStatus === "closed"}
      // A sub-agent row is marked by its indent and ↳; its lineage is the
      // title's tooltip.
      titleHint={origin
        ? `${session.id}\nSub-agent of ${origin.parentSessionId} (depth ${origin.depth}, ${"external" in origin.agent ? `agent ${origin.agent.external.agentId} on ${origin.agent.external.environmentId}` : `profile ${origin.agent.profileId} rev ${origin.agent.revision}`})`
        : session.id}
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
      {showSessionIds && <ListRowLine mono title={session.id}>{session.id}</ListRowLine>}
      {visibleMetadata.map(({ key, value }) => (
        <ListRowLine key={key} mono className="text-[11px]" title={`${key}=${value}`}>
          {key}={value}
        </ListRowLine>
      ))}
    </ListRow>
  );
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
  const title = session.data?.displayName?.trim() || UNNAMED_SESSION_TITLE;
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
  const [stoppingRunId, setStoppingRunId] = useState<string | null>(null);
  const [cancellingQueued, setCancellingQueued] = useState<Set<string>>(() => new Set());
  const [steeringQueued, setSteeringQueued] = useState<string | null>(null);
  const queueActions = useRef(new Set<string>());
  const [followRequest, setFollowRequest] = useState(0);
  const draftKey = sessionDraftKey(universeId, sessionId);
  const [sendError, setSendError] = useState<string | null>(() => settings.get(SETTINGS.firstSend(draftKey))?.error ?? null);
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
    if (mode === "steer") return steer(message, steerTargetRunId);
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
            ...messageBody(canChooseModel ? message : { ...message, options: undefined }),
            submissionId,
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

  const steer = async ({ text, attachments }: ComposerMessage, runId: string | null) => {
    if (!runId) {
      setSendError("There is no run to steer yet — wait a moment and try again, or press Enter to queue it.");
      return false;
    }
    const id = crypto.randomUUID();
    if (currentScope.current === submissionScope) {
      updateSubmission({ type: "send", submission: {
        id, kind: "steering", runId, enqueueIfFinished: true, text, media: echoMedia(attachments), queued: false,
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
            enqueueIfFinished: true,
            ...(attachments.length ? { attachments: attachments.map(wireAttachment) } : {}),
          },
        ),
        () => currentScope.current === submissionScope,
      );
      if (accepted) {
        const { run, steeringId } = accepted;
        updateSubmission({ type: "accepted", id, runId: run.id, status: run.status, steeringId });
        if (!steeringId && ["completed", "cancelled", "failed"].includes(run.status)) void session.refetch();
      }
      if (currentScope.current === submissionScope) setFollowRequest((request) => request + 1);
      return true;
    } catch (error) {
      updateSubmission({ type: "withdrawn", id });
      if (currentScope.current === submissionScope) setSendError(error instanceof Error ? error.message : String(error));
      return false;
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
    if (!session.data || !canSteer || !canStop || closed || (controlledGate && !directInput)
      || !target || target === runId || queueActions.current.size > 0) return;
    queueActions.current.add(runId);
    setSteeringQueued(runId);
    setSendError(null);
    try {
      const accepted = await postUntilAccepted(
        () => api<SessionRunSteered>("POST",
          `/api/ui/universes/${universeId}/sessions/${sessionId}/runs/${target}/steer`, { queuedRunId: runId }),
        () => currentScope.current === submissionScope,
      );
      if (!accepted || currentScope.current !== submissionScope) return;
      const sent = resolvedPending.find(item => item.runId === runId);
      if (sent) updateSubmission({ type: "withdrawn", id: sent.id });
      reconcileRuns([{ id: runId, status: "cancelled", acceptedAtMs: 0, source: { type: "input" } }]);
      setFollowRequest(request => request + 1);
    } catch (error) {
      if (currentScope.current === submissionScope) setSendError(error instanceof Error ? error.message : String(error));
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
          title={session.data && <SessionTitle name={session.data.displayName} />}
          titleHint={sessionId}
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
          currentNameSource={session.data?.displayNameSource}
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
              {submissionView.notices.map((notice) => (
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
          onSteer={session.data && supportsSteering && canControl && canStop && (!controlledGate || directInput) ? (runId) => void steerQueued(runId) : undefined}
          canSteer={canSteer && steeringQueued === null}
        />
      )}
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
        onSend={async (message, mode) => {
          const pending = SETTINGS.firstSend(draftKey);
          const recovery = settings.get(pending);
          const sent = await send(message, mode, firstMessageRetry(draftKey, message));
          if (!recovery) return;
          if (sent) void settings.reset(pending).catch(() => {});
          else composer.current?.refill(message);
        }}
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
  if (run?.source.type === "detachedPromise") return `Result of ${run.source.promiseId}`;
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
