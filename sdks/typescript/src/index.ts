export { LightspeedApiError, LightspeedParameterError, LightspeedTransportError } from "./errors.js";
export { prepareHttpRequest } from "./http-request.js";
export {
  LightspeedClient,
  generateSubmissionId,
} from "./client.js";
export type {
  ApiRequest,
  WatchOptions,
  AwaitRunOptions,
  AwaitRunResult,
  CallOptions,
  DownloadOptions,
  LightspeedClientOptions,
  ReadEventsOptions,
  SessionEventKindOf,
  SessionEventType,
  StartRunOptions,
  SteerRunOptions,
  TerminalRunStatus,
  TerminalRunView,
} from "./client.js";
export { CLIENT_HELPERS } from "./generated/helpers.js";
export { runTimeline } from "./run-timeline.js";
export type { RunTimelineItem, RunTimelineTool } from "./run-timeline.js";
export { transcriptAuthor, transcriptMetadata } from "./transcript-metadata.js";
export type { TranscriptMessageAuthor, TranscriptMessageMetadata } from "./transcript-metadata.js";
export {
  OPERATIONS,
  OPERATION_INFO,
  NOTIFICATIONS,
} from "./generated/operations.js";
export type {
  OperationId,
  OperationMap,
  OperationParams,
  OperationResult,
  NotificationOperationId,
} from "./generated/operations.js";
export type * from "./generated/types.js";

export {
  applySessionFollowUpdate,
  readSessionFollowStream,
  sameSessionDraft,
  sessionFollowState,
} from "./session-follow.js";
export type { SessionFollowFrame, SessionFollowState } from "./session-follow.js";
export { readEventStream } from "./event-stream.js";
export type { ServerSentEvent } from "./event-stream.js";

export { normalizeEndpoint } from "./endpoint.js";

export type { FileUploadOptions, FileUploadPhase } from "./file-upload.js";
