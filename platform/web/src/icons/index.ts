/// The icons components import, by role: `import { DeleteIcon } from "@/icons"`.
/// Roles are named by what they stand for rather than how they look, so a
/// concept keeps one icon everywhere. The contract is `IconSet` in
/// roles.ts; the library behind it is chosen here, at build time, so only
/// that library ships. Switching libraries is the import below.
///
/// Every icon is tagged with `data-icon-role`, which the icon scale token and
/// tests select on regardless of the library drawing it. Universe icons are
/// illustrations, not part of the library (components/universe-icon.tsx).

import { createElement } from "react";
import type { IconComponent, IconSet } from "./roles";
import { phosphor as library } from "./phosphor";

export type { IconComponent, IconSet, IconLibrary } from "./roles";

/// The active library's name, such as `phosphor`.
export const ICON_LIBRARY = library.name;

function tagged(Icon: IconComponent, attribute: string, value: string): IconComponent {
  const Tagged: IconComponent = (props) => createElement(Icon, { [attribute]: value, ...props });
  Tagged.displayName = value;
  return Tagged;
}

function tagAll<T extends { [K in keyof T]: IconComponent }>(icons: T, attribute: string): T {
  return Object.fromEntries(
    (Object.entries(icons) as [string, IconComponent][]).map(([name, Icon]) => [name, tagged(Icon, attribute, name)]),
  ) as T;
}

const icons: IconSet = tagAll(library.icons, "data-icon-role");

// Every role in IconSet, in the order roles.ts declares them.
export const {
  SessionIcon, WorkspaceIcon, EnvironmentIcon, EnvironmentProviderIcon, ModelIcon, McpServerIcon, ProfileIcon,
  CredentialIcon, VaultIcon, TemplateIcon, ApiKeyIcon, MemberIcon, UserAdminIcon, AuditLogIcon, UniversesIcon, ApplicationIcon,
  SettingsIcon, FeatureOffIcon, BotIcon, BotAvatarIcon, UserIcon, SecurityIcon, SecretIcon, AppearanceIcon,
  AdminIcon, ManagedIcon, PrivateIcon, SharedIcon, SignInIcon, SignOutIcon, RevokeIcon, DisconnectIcon,
  LightThemeIcon, DarkThemeIcon, SystemThemeIcon, ReducedMotionOnIcon, ReducedMotionOffIcon, ReducedMotionSystemIcon, GitHubLogo, OpenAiLogo, AnthropicLogo, CompatibleProviderLogo,
  ToolsIcon, SubAgentIcon, ParentAgentIcon, SessionMainThreadIcon, SessionSubThreadIcon, CodeModeIcon, WebIcon, TimerIcon, MetadataIcon, RetentionIcon, ThinkingIcon,
  ExploreToolIcon, EditToolIcon, ExecuteToolIcon, CodeToolIcon, McpToolIcon, DelegateToolIcon, AwaitToolIcon,
  EmitToSelfIcon, OtherToolIcon, ToolGroupIcon, BotEventIcon, ScheduleIcon, WebhookIcon,
  InboxIcon, PollIcon, CommandIcon, ActivityIcon, AddIcon, AttachIcon, EditIcon, EditFilesIcon, SaveIcon,
  DeleteIcon, MoveUpIcon, MoveDownIcon, ArchiveIcon, SessionCloseIcon, CopyIcon, CopyLinkIcon, DownloadIcon, UploadIcon, UploadFolderIcon, NewFileIcon,
  NewFolderIcon, ShareIcon, CompactIcon, ConfigureIcon, FilterIcon, SelectModeIcon, SourceViewIcon, PreviewIcon, FormViewIcon, JsonViewIcon, SendIcon, SubmitIcon, QueueIcon,
  SteerIcon, StopIcon, PauseIcon, ResumeIcon, RetryIcon, RotateSecretIcon, ResetIcon, ReplayIcon, RefreshIcon,
  GenerateIcon, DictateIcon, DictationUnavailableIcon, ApproveIcon, RejectIcon, RemoveIcon, CancelIcon, DismissIcon,
  MoreIcon, SearchIcon, BackIcon, GoToIcon, NewTabIcon, ExpandIcon, ExpandToolsIcon, CollapseToolsIcon, CollapseIcon, DropdownCaretIcon, ShowMoreIcon,
  ShowLessIcon, RowLinkIcon, SwitcherIcon, LoadingIcon, SelectedIcon, DefaultIcon, CopiedIcon, StepDoneIcon, SuccessIcon,
  WarningIcon, InfoIcon, FailedIcon, CancelledIcon, WaitingIcon, ApprovalIcon, QuestionIcon, LockedIcon, FileIcon, FolderIcon, FolderOpenIcon, FolderClosedIcon,
  DocumentIcon, UnknownFileIcon, FilePdfIcon, FileDocIcon, FileXlsIcon, FilePptIcon, FileTxtIcon, FileMdIcon, FileCsvIcon, FilePngIcon, FileJpgIcon, FileSvgIcon, FileTsIcon, FileTsxIcon, FileJsIcon, FileJsxIcon, FilePyIcon, FileRsIcon, FileCIcon, FileCppIcon, FileCSharpIcon, FileCssIcon, FileHtmlIcon, FileVueIcon, FileSqlIcon, FileIniIcon, FileZipIcon, FileCodeIcon, FileImageIcon, FileAudioIcon, FileVideoIcon, FileArchiveIcon,
  ImageUnavailableIcon, CheckedIcon, FieldCaretIcon, SelectTriggerIcon, ScrollUpIcon,
  ScrollDownIcon, SubmenuIcon, DialogCloseIcon, ClearFieldIcon, ChipRemoveIcon, SidebarToggleIcon,
  ScrollToBottomIcon, HelpIcon, HelpManualIcon, HelpTourIcon, HelpShowMeIcon, PreviousStepIcon, NextStepIcon,
  DebugIcon, FeedbackIcon, DesignIcon, ExportCodeIcon, NotificationIcon, EmailIcon, ThemesSameIcon,
  ThemesDifferIcon,
} = icons;
