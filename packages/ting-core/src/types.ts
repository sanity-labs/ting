import type { StructureFinding } from "./error.js";

// --- Common options & pagination ---

export interface RequestOptions {
  signal?: AbortSignal;
}

export interface WriteOptions extends RequestOptions {
  idempotencyKey?: string;
}

export interface CursorPage<T> {
  items: T[];
  next: string | null;
}

export interface QueryResult<T> {
  items: T[];
  more: boolean;
  through: number | null;
}

// --- Identity & Actors ---

export type ActorKind = "agent" | "human" | "system";
export type DeliveryRoute = "stdout" | "codex" | "claude" | "opencode" | "spinor";

export interface AssignedTaskSummary {
  id: string;
  state: WorkflowState;
  path: string;
  description: string | null;
}

export interface JoinedTing {
  id: string;
  title: string;
  slug: string | null;
  cores: unknown[];
  welcome: string;
  last_connected_ms: number | null;
  last_activity_ms: number | null;
  tasks?: AssignedTaskSummary[] | null;
}

export interface MeStatus {
  actor_id: string;
  agent_id: string;
  kind: ActorKind;
  name: string;
  description: string;
  harness: string | null;
  protected: boolean;
  route: string | null;
  connected: boolean;
  dismissed?: boolean;
  slug?: string | null;
  commands?: ActorCommand[];
  join_all?: boolean;
  joined: JoinedTing[];
  identity?: string;
  session?: string;
  lease?: string;
}

export interface MeGetParams {
  view?: "joins";
}

export interface MeUpdateParams {
  name?: string;
  description?: string;
  kind?: ActorKind;
}

export interface MeCloseParams {
  reason?: string;
}

export interface CloseIdentityResult {
  actor_id: string;
  closed_ms: number;
  reason: string | null;
}

export type ActorFilter = "active" | "all" | "inactive" | "connected";

export interface ActorCommand {
  name: string;
  doc: string;
  params?: {
    name: string;
    type: "text" | "number" | "flag" | "enum";
    doc?: string;
    required?: boolean;
    values?: string[];
  }[];
}

export interface CommandInvocation {
  name: string;
  args: Record<string, string | boolean | number>;
}

export interface Actor {
  slug?: string | null;
  commands?: ActorCommand[];
  id: string;
  actor_id: string;
  agent_id: string;
  name: string;
  description: string;
  kind: ActorKind;
  closed_ms: number | null;
  close_reason: string | null;
  public_keys: string | null;
  last_connected_ms: number | null;
  last_activity_ms: number | null;
  connected: boolean;
  dismissed?: boolean;
  active: boolean;
}

export type ActorProfile = Pick<Actor, "id" | "name" | "description" | "kind" | "connected" | "dismissed"> & {
  slug: string | null;
  identity?: string;
  commands: ActorCommand[];
};

export type PublishedActor = Pick<Actor, "id" | "name" | "description" | "connected" | "dismissed"> & {
  slug: string;
};

export type ListServicesParams = Pick<ListActorsParams, "ting" | "cursor" | "limit">;

export interface ListActorsParams {
  ting?: string;
  filter?: ActorFilter;
  id?: string;
  limit?: number;
  cursor?: string;
}

// --- Tings catalog ---

export type TingState = "live" | "archived";
export type TingFilter = "live" | "archived" | "all";

export interface Ting {
  id: string;
  slug: string | null;
  title: string;
  description: string;
  state: TingState;
  welcome: string;
  joined?: boolean;
}

export interface ListTingsParams {
  filter?: TingFilter;
  limit?: number;
  cursor?: string;
}

export interface CreateTingParams {
  title: string;
  slug?: string;
  description?: string;
  welcome?: string;
}

export interface UpdateTingParams {
  title?: string;
  slug?: string;
  description?: string;
  welcome?: string;
}

export interface ArchiveTingResult {
  id: string;
  slug: string | null;
  state: "archived";
}

// --- Messages, Events & Feed ---

export interface EventResourceTarget {
  id: string;
  reference: string;
}

export interface EventWorkflowRef {
  id: string;
  state: WorkflowState;
  assignee: string | null;
  description: string | null;
}

export interface EventCause {
  run: string;
  event: string;
  root: string;
}

export interface TingEvent {
  command?: CommandInvocation;
  result?: Record<string, unknown>;
  id: string;
  type: string;
  ting: string;
  reference: string;
  to: string[];
  sender: string;
  sender_name?: string;
  created_ms: number;
  thread_id: string | null;
  reply_to: string | null;
  tldr: string | null;
  has_body: boolean;
  seq?: number;
  body?: string | null;
  resources?: EventResourceTarget[];
  workflow?: EventWorkflowRef;
  cause?: EventCause;
}

export interface LedgerEvent extends TingEvent {
  seq: number;
  sender_name: string;
}

export interface MessageDetail extends TingEvent {
  sender_name: string;
  body: string | null;
}

export interface FeedEvent extends TingEvent {
  seq: number;
  ordinal: number;
  routed_ms: number;
  summary: string | null;
  kind: "resource" | "dm";
  rule?: "owner";
  because?: string;
}

export interface SubscriptionRecord {
  ting: string;
  reference: string;
  id: string;
  target: string;
  events: string[];
  because: string | null;
}

export interface SystemWorkflowExplanation {
  id: "system";
  workflows: string[];
  because: string;
}

export interface SystemOwnerExplanation {
  id: "system";
  rule: "owner";
  because: string;
}

export type FeedSubscriptionExplanation =
  | SubscriptionRecord
  | SystemWorkflowExplanation
  | SystemOwnerExplanation;

export interface FeedDelivery extends FeedEvent {
  body: string | null;
  direct: boolean;
  subscriptions: FeedSubscriptionExplanation[];
}

export interface FeedSubscriptionsView {
  direct: boolean;
  subscriptions: FeedSubscriptionExplanation[];
}

export interface FeedReferenceView {
  reference: string;
}

export interface ListFeedParams {
  ting?: string;
  from?: string;
  to?: string;
  thread?: string;
  search?: string;
  since?: string;
  after?: number;
  before?: number;
  limit?: number;
  cursor?: string;
}

export interface PollFeedParams {
  after?: number;
  ting?: string;
  limit?: number;
  wait?: number;
}

export interface FeedPollResult {
  events: FeedEvent[];
  next: number;
}

export interface ListMessagesParams {
  after?: number;
  before?: number;
  from?: string;
  to?: string;
  thread?: string;
  search?: string;
  since?: string;
  until?: string;
  bodies?: boolean;
  limit?: number;
}

export interface SendMessageParams {
  command?: CommandInvocation;
  to: string[];
  tldr: string;
  body?: string;
}

export interface ReplyMessageParams {
  result?: Record<string, unknown>;
  reply_to: string;
  tldr: string;
  body?: string;
}

export interface NotifiedActor {
  id: string;
  name: string | null;
}

export interface SendMessageNotified {
  count: number;
  actors?: NotifiedActor[];
}

export interface SendMessageResult {
  id: string;
  reference: string;
  thread_id: string;
  reply_to: string | null;
  resources: string[];
  notified: SendMessageNotified;
  commit: string;
  findings?: StructureFinding[];
}

// --- Connection lease ---

export interface HoldConnectionParams {
  instance?: string;
  route?: DeliveryRoute;
  tings?: string[];
  name?: string;
  description?: string;
  kind?: ActorKind;
  /**
   * Interval in ms between lease renewals. Default: 10_000 (tingd lease TTL is 45s).
   * In Node, the background timer is unreferenced so it does not keep the process alive on its own.
   */
  renewIntervalMs?: number;
  /** Per-renewal timeout in ms so a hung renewal cannot block later attempts. Default: min(renewIntervalMs, 10_000). */
  renewTimeoutMs?: number;
  /** Called if the held lease expires, is superseded, or is rejected on renewal. */
  onLost?: (error: import("./error.js").TingError) => void;
}

export interface ConnectionLease {
  readonly lease: string;
  readonly instance: string;
  readonly status: MeStatus;
  readonly active: boolean;
  release(options?: RequestOptions): Promise<void>;
}

// --- Restricted tokens ---

export type RestrictedAction =
  | "identity.close"
  | "message.send"
  | "resource.read"
  | "resource.write";

export interface RestrictManifest {
  identity?: string;
  name?: string;
  description?: string;
  tings?: "*" | "subscribed" | string[];
  users?: "*" | string[];
  actions?: "*" | RestrictedAction[];
  manage?: {
    tings?: boolean;
    subscriptions?: boolean;
  };
  expires?: string;
}

export interface RestrictedTokenResult {
  token: string;
  expires: string | null;
}

// --- Scoped ting operations ---

export interface JoinParams {
  name?: string;
  description?: string;
  kind?: ActorKind;
}

export interface ExecParams {
  script: string;
  read_only?: boolean;
  message?: string;
}

export interface ExecResult {
  stdout: string;
  stderr: string;
  exit_code: number;
  committed?: boolean;
  commit?: string;
  version?: number;
  findings?: StructureFinding[];
}

// --- Resources ---

export type ResourceKind = "file" | "folder";
export type ResourceInclude = "workflow" | "subscribers" | "content" | "messages" | "children";

export interface ResourceFlag {
  /** Missing on older servers. Check revision against content_revision. */
  status?: "current" | "superseded";
  actor: string | null;
  at: number;
  revision: number;
}

export interface ResourceMessageSummary {
  count: number;
  latest_ms: number | null;
  seq: number | null;
}

export interface ResourceMeta {
  id: string;
  path: string;
  reference: string;
  revision: number | null;
  kind: ResourceKind;
  owner: string | null;
  creator: string | null;
  fields: Record<string, string>;
  created_ms: number;
  updated_ms: number;
  archived?: boolean;
  flags?: Record<string, ResourceFlag>;
  size?: number;
  format?: "text" | "binary";
  storage?: "inline" | "blob";
  blake3?: string;
  content_revision?: number | null;
  workflow?: Workflow | null;
  subscribers?: string[];
  automations?: unknown[];
  content?: string;
  children?: number;
  messages?: ResourceMessageSummary;
  commit?: string;
  version?: number;
  findings?: StructureFinding[];
}

export interface SetFieldsParams {
  fields?: Record<string, string>;
  owner?: string;
}

export interface SearchResourcesParams {
  text?: string;
  scope?: string;
  ext?: string[];
  kind?: ResourceKind[];
  owner?: string[];
  assigned_to?: string[];
  subscribed_by?: string[];
  state?: ("pending" | "in-progress")[];
  sort?: "created" | "updated";
  reverse?: boolean;
  created_since?: string;
  updated_since?: string;
  all?: boolean;
}

export interface SearchHit {
  path: string;
  id: string;
  reference: string;
  kind: ResourceKind;
  revision: number | null;
  created_ms: number;
  updated_ms: number;
  excerpt: string;
}

export interface SearchResult {
  items: SearchHit[];
}

export interface RestoreResourceParams {
  target: string;
  revision: number;
  dest?: string;
}

export interface CopyResourceParams {
  source: string;
  dest: string;
  recursive?: boolean;
  at?: number;
  message?: string;
}

export interface CopyResult {
  reference: string;
  commit?: string;
  version?: number;
  findings?: StructureFinding[];
}

// --- Workflows ---

export type WorkflowState = "pending" | "in-progress" | "completed" | "cancelled";

export interface Workflow {
  ting: string;
  id: string;
  reference: string;
  type: string;
  resource: string;
  path: string;
  description: string | null;
  state: WorkflowState;
  assignee: string | null;
  creator: string | null;
  created_ms: number;
  updated_ms: number;
  commit?: string;
  version?: number;
  findings?: StructureFinding[];
}

export interface ListWorkflowsParams {
  glob?: string;
  all?: boolean;
  state?: WorkflowState;
  assigned_to?: string;
  unassigned?: boolean;
}

export interface ListWorkflowsResult {
  items: Workflow[];
}

export interface WorkflowStartOptions {
  type?: string;
  description?: string;
  assign?: string;
  state?: WorkflowState;
  claim?: boolean;
}

export interface CreateWorkflowParams extends WorkflowStartOptions {
  target: string;
  content?: string;
}

export interface StartWorkflowParams extends WorkflowStartOptions {
  target: string;
}

export interface UpdateWorkflowParams {
  assign?: string;
  state?: string;
  description?: string;
}

// --- Subscriptions ---

export interface SubscriptionItem extends SubscriptionRecord {
  path: string | null;
  created_ms: number;
}

export interface ListSubscriptionsParams {
  matching?: string;
  limit?: number;
  cursor?: string;
}

export interface AddSubscriptionParams {
  target: string;
  events?: string[];
  because?: string;
}

export interface AddSubscriptionResult extends SubscriptionRecord {
  commit?: string;
}

export interface RemoveSubscriptionResult extends SubscriptionRecord {
  unsubscribed: true;
  commit?: string;
}

// --- History ---

export interface HistoryCurrentResult {
  ting: string;
  current: number;
}

export interface HistoryRangeParams {
  glob: string;
  since: number;
  until?: number;
}

export interface HistoryChange {
  change: "A" | "D" | "R" | "M" | "T";
  id: string;
  revision: number;
  kind: ResourceKind;
  path: string;
  from: string | null;
  matched: string;
}

export interface HistoryChangedResult {
  ting: string;
  since: number;
  until: number;
  items: HistoryChange[];
}

export interface HistoryDiffResult {
  ting: string;
  since: number;
  until: number;
  diff: string;
}

export interface HistoryShowParams {
  target: string;
  at: number;
}

export interface FileVersion {
  id: string;
  revision: number;
  ting: string;
  size: number;
  format: "text" | "binary";
  storage: "inline" | "blob";
  blake3: string;
  content?: string;
  download?: string;
}

export interface HistoryShowResult extends FileVersion {
  path: string;
  at: number;
}

export interface FileVersionEntry {
  flag_history?: { name: string; actor: string | null; at: number; cleared: boolean }[];
  revision: number;
  author: string | null;
  created_ms: number;
  available: boolean;
  size: number;
  format: "text" | "binary";
  message: string | null;
}

export interface FileVersionsResult {
  flag_history_truncated?: boolean;
  id: string;
  deleted: boolean;
  items: FileVersionEntry[];
}

export interface HistoryCommit {
  version: number;
  id: string;
  actor: string | null;
  created_ms: number;
  message: string | null;
  changes: number;
}

// --- Structure ---

export interface StructureTemplateSummary {
  name: string;
  description: string;
  default: boolean;
}

export interface StructureCatalogType {
  name: string;
  kind: ResourceKind;
  purpose: string;
  usage: string;
  bindings: string[];
  templates: StructureTemplateSummary[];
}

export interface StructureAbsent {
  structure: "absent";
  defined: false;
}

export interface StructureCatalog {
  structure: "catalog";
  types: StructureCatalogType[];
  unbound: StructureCatalogType[];
  templates_only: boolean;
}

export interface StructureRuleDescription {
  kind: ResourceKind | "resource";
  purpose?: string;
  usage?: string;
  addressable: boolean;
  workflows: string[];
  source?: string;
  format?: string | null;
  summary?: string;
  additional: boolean;
  schema?: string | null;
  patterns?: Record<string, string>;
  matched?: string;
  presence?: string;
  declaration?: string;
  type?: string | null;
}

export interface StructureDetail extends StructureRuleDescription {
  structure: "detail";
  children?: StructureRuleDescription[];
  path?: string;
  exists?: boolean;
  values?: Record<string, string>;
  id?: string;
  bindings?: string[];
  templates?: StructureTemplateSummary[];
}

export interface StructureSchema {
  structure: "schema";
  document: unknown;
}

export interface StructureTemplateParameter {
  description: string;
  type?: string;
  enum?: unknown[];
  required: boolean;
  example?: unknown;
  default?: unknown;
}

export interface StructureTemplateDetail {
  structure: "template";
  name: string;
  type: string;
  default: boolean;
  description: string;
  parameters: Record<string, StructureTemplateParameter>;
  source: string;
  paths: string[];
  preview?: string;
}

export type StructureGetResult =
  | StructureAbsent
  | StructureCatalog
  | StructureDetail
  | StructureSchema
  | StructureTemplateDetail;

export type StructureGetParams =
  | string
  | { target?: string; schema?: boolean; type?: never; templates?: never; template?: never }
  | { type: string; schema?: boolean; target?: never; templates?: never; template?: never }
  | { templates: true | string; target?: never; type?: never; template?: never; schema?: never }
  | { template: string; target?: never; type?: never; templates?: never; schema?: never };

export interface StructureValidateValid {
  structure: "validate";
  valid: true;
  findings: StructureFinding[];
}

export type StructureValidateResult = StructureAbsent | StructureValidateValid;

export interface StructureCreateParams {
  name: string;
  target: string;
  template?: string;
  dry_run?: boolean;
  parameters?: Record<string, string | number | boolean> | string[];
}

export interface StructureCreatedPath {
  path: string;
  kind: ResourceKind;
  size?: number;
  binary?: boolean;
  content?: string;
}

export interface StructureCreateResult {
  structure: "create";
  path: string;
  template: string;
  dry_run: boolean;
  examples: string[];
  values: Record<string, string>;
  paths: StructureCreatedPath[];
  findings: StructureFinding[];
  commit?: string;
  version?: number;
}

// --- Queries (POST /v1/query & future live views) ---

export interface TingsQuery {
  type: "tings";
  filter?: TingFilter;
  limit?: number;
}

export interface ActorsQuery {
  type: "actors";
  id?: string;
  ting?: string;
  filter?: ActorFilter;
  limit?: number;
}

export interface ResourceQuery {
  type: "resource";
  ting: string;
  id?: string;
  path?: string;
  include?: ResourceInclude[];
}

export interface ResourcesQuery {
  type: "resources";
  ting: string;
  path: string;
  include?: Exclude<ResourceInclude, "content">[];
  limit?: number;
  start?: string;
  kind?: ResourceKind;
  owner?: string;
  assigned_to?: string;
  state?: "pending" | "in-progress";
}

export interface WorkflowsQuery {
  type: "workflows";
  ting: string;
  path?: string;
  state?: WorkflowState;
  assigned_to?: string;
  unassigned?: boolean;
  all?: boolean;
  limit?: number;
}

export interface SearchQuery {
  type: "search";
  ting: string;
  text: string;
  path?: string;
  limit?: number;
}

export interface LedgerQueryFields {
  ting: string;
  after?: number;
  before?: number;
  from?: string;
  to?: string;
  thread?: string;
  search?: string;
  since?: string;
  until?: string;
  bodies?: boolean;
  limit?: number;
}

export interface MessagesQuery extends LedgerQueryFields {
  type: "messages";
}

export interface EventsQuery extends LedgerQueryFields {
  type: "events";
}

export interface HistoryQuery {
  type: "history";
  ting: string;
  after?: number;
  before?: number;
  limit?: number;
}

export interface FeedQuery {
  type: "feed";
  ting?: string;
  after?: number;
  before?: number;
  limit?: number;
}

export type TingQuery =
  | TingsQuery
  | ActorsQuery
  | ResourceQuery
  | ResourcesQuery
  | WorkflowsQuery
  | SearchQuery
  | MessagesQuery
  | EventsQuery
  | HistoryQuery
  | FeedQuery;

export interface QueryRowMap {
  tings: Ting;
  actors: Actor;
  resource: ResourceMeta;
  resources: ResourceMeta;
  workflows: Workflow;
  search: SearchHit;
  messages: LedgerEvent;
  events: LedgerEvent;
  history: HistoryCommit;
  feed: FeedEvent;
}

export type QueryRow<Q extends TingQuery> = QueryRowMap[Q["type"]];

// --- Files ---

export interface FileGetParams {
  /** Conditional ETag(s) (bare 64-hex digest, quoted ETag, or `"*"`). Returns `{ notModified: true }` on HTTP 304. */
  ifNoneMatch?: string | string[];
}

export interface FileGetContentResult {
  notModified: false;
  bytes: Uint8Array;
  text(): string;
  etag: string | null;
  blake3: string | null;
  contentType: string | null;
}

export interface FileGetNotModifiedResult {
  notModified: true;
  bytes: null;
  etag: string | null;
  blake3: string | null;
  contentType: null;
}

export type FileGetResult = FileGetContentResult | FileGetNotModifiedResult;

export interface FilePutParams {
  /** Require the existing file's BLAKE3 digest (bare 64-hex or quoted ETag) to match. */
  ifMatch?: string;
  /** Require the path to be absent (`If-None-Match: *`). Cannot be combined with `ifMatch`. */
  createOnly?: boolean;
}

export interface FilePutResult {
  path: string;
  id: string;
  revision: number;
  blake3: string;
  commit?: string;
  version?: number;
  etag: string | null;
}

export interface FileDeleteParams {
  /** Require the existing file's BLAKE3 digest (bare 64-hex or quoted ETag) to match. */
  ifMatch?: string;
}

export interface FileDeleteResult {
  path: string;
  id: string;
  revision: number;
  blake3: null;
  commit: string;
  version: number;
}

export type FileCommitChange =
  | {
      op: "put";
      path: string;
      content: string;
      /** Bare 64-hex BLAKE3 digest, `null` to require absence, or omit for unconditional. */
      ifMatch?: string | null;
    }
  | {
      op: "delete";
      path: string;
      /** Bare 64-hex BLAKE3 digest, or omit for unconditional. */
      ifMatch?: string;
    }
  | {
      op: "check";
      path: string;
      /** Bare 64-hex BLAKE3 digest, or `null` to require absence. */
      ifMatch: string | null;
    };

export interface FileCommitParams {
  message?: string;
  changes: FileCommitChange[];
}

export interface FileCommitEntry {
  path: string;
  id: string;
  revision: number;
  blake3: string | null;
}

export interface FileCommitResult {
  commit?: string;
  version?: number;
  files: FileCommitEntry[];
}
