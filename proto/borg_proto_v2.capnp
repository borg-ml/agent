# Borg Protocol v2: canonical Cap'n Proto schema for every application message carried inside
# Borg Remote v2 AEAD frames (native/borg_crypto/borg_crypto.h).
#
# Wire framing: each decrypted AEAD frame payload is one standard Cap'n Proto framed message
# (segment table, then 8-byte aligned segments whose first word is the root struct pointer), or
# its standard packed encoding. BorgFrameHeader.kind (byte 2) selects the root struct; the struct
# annotated `$kind(K)` below is the root for kind K, and the frame lane (byte 1) must equal its
# `$lane`. L3_BULK payloads are capped at 4096 bytes.
#
# Validation beyond Cap'n Proto itself is declared with the annotations below and enforced by
# every generated codec (tools/gen_capnp.py): Text is valid UTF-8 within `$maxLen` bytes, Data
# with `$fixedLen(N)` is exactly N bytes (null only when `$optional`), `$uuidV7` Data is a 16-byte
# RFC 9562 UUIDv7, list lengths stay within `$maxCount`, and `$closed` enums reject unknown
# values. Every other enum is open: unknown values (and unknown RenderBlock variants) from a newer
# peer decode without error. Optional scalars use an explicit `hasX` flag before `x`.
#
# Every mutating command carries `clientCmdId @0 :Data` (16-byte UUIDv7). borgd applies it in the
# same SQLite transaction as the effect; a replay returns CommandAck{status = duplicate} with the
# original appliedSeq. ApprovalRequested.confirmationToken is opaque daemon-minted bytes that
# clients echo verbatim in ApproveAction.
#
# Evolution: add fields only with new ordinals at the end, add enumerants and RenderBlock variants
# freely; never renumber, retype or remove. Changed meanings need a new protoVersion.

@0xd4a1c3e2b7f60519;

const protoVersion :UInt16 = 2;
const maxFramePayload :UInt32 = 65535;
const bulkLaneMaxPayload :UInt32 = 4096;
const traversalLimitWords :UInt32 = 65536;
const nestingLimit :UInt32 = 16;

# ---- Codec annotations ------------------------------------------------------------------------

annotation kind(struct) :UInt8;           # BorgFrameHeader.kind whose root is this struct
annotation lane(struct) :Lane;            # required frame lane for that kind
annotation direction(struct) :Direction;
annotation mutating(struct) :Void;        # mutating command: clientCmdId @0, idempotent replay
annotation maxLen(field) :UInt32;         # Text/Data byte limit (Text excludes the NUL)
annotation minLen(field) :UInt32;
annotation fixedLen(field) :UInt32;       # Data (or each List(Data) element) is exactly N bytes
annotation optional(field) :Void;         # null pointer means absent
annotation maxCount(field) :UInt32;       # list element limit
annotation uuidV7(field) :Void;           # 16-byte UUIDv7 (version 7, RFC 9562 variant)
annotation closed(enum) :Void;            # unknown enumerants are rejected

enum Direction {
  clientToDaemon @0;
  daemonToClient @1;
}

# QoS lane, identical to BORG_LANE_* in native/borg_crypto/borg_crypto.h (frame header byte 1).
enum Lane $closed {
  l0Control @0;
  l1Focused @1;
  l2BgSummary @2;
  l3Bulk @3;
}

enum Platform {
  unknown @0;
  ios @1;
  android @2;
  web @3;
  desktop @4;
  tui @5;
}

enum TurnState {
  idle @0;
  queued @1;
  running @2;
  awaitingApproval @3;
  awaitingInput @4;
  cancelling @5;
  completed @6;
  failed @7;
  cancelled @8;
}

enum ToolStatus {
  pending @0;
  running @1;
  succeeded @2;
  failed @3;
  cancelled @4;
}

enum RiskLevel {
  low @0;
  medium @1;
  high @2;
  critical @3;
}

enum ApprovalDecision {
  unspecified @0;
  approveOnce @1;
  approveSession @2;
  deny @3;
}

enum DictationState {
  idle @0;
  listening @1;
  transcribing @2;
  done @3;
  error @4;
}

enum HealthState {
  connected @0;
  degraded @1;
  reconnecting @2;
  offline @3;
}

enum NoticeLevel {
  info @0;
  warning @1;
  error @2;
}

enum GoalAction {
  unspecified @0;
  set @1;
  pause @2;
  resume @3;
  complete @4;
  abandon @5;
}

enum PlanItemStatus {
  pending @0;
  inProgress @1;
  blocked @2;
  awaitingReview @3;
  completed @4;
}

enum PushProvider {
  unspecified @0;
  apns @1;
  fcm @2;
  webPush @3;
}

enum CaptureKind {
  unspecified @0;
  screenshot @1;
  clipboard @2;
  file @3;
  camera @4;
  selection @5;
}

enum DeltaOp {
  unspecified @0;
  appendText @1;
  replace @2;
  setToolStatus @3;
}

enum AckStatus {
  accepted @0;
  duplicate @1;
  rejected @2;
}

enum ResyncReason {
  unspecified @0;
  seqGap @1;
  bufferOverflow @2;
  schemaChange @3;
  serverRestart @4;
}

enum WakeReason {
  unspecified @0;
  approvalNeeded @1;
  question @2;
  turnCompleted @3;
  turnFailed @4;
  mention @5;
}

enum ErrorCode {
  unspecified @0;
  unsupportedVersion @1;
  malformed @2;
  laneViolation @3;
  tooLarge @4;
  unknownKind @5;
  unauthorized @6;
  rateLimited @7;
  invalidToken @8;
  internal @9;
}

# ---- RenderBlock: canonical render model shared by every client renderer -------------------

# Exactly one variant is set. A variant added by a newer daemon reaches older clients as an
# unknown discriminant, which they render as a placeholder instead of failing the frame.
struct RenderBlock {
  union {
    markdown @0 :Markdown;
    thinking @1 :Thinking;
    toolCallCard @2 :ToolCallCard;
    diffHunk @3 :DiffHunk;
    imageRef @4 :ImageRef;
    approvalCard @5 :ApprovalCard;
    subagentTree @6 :SubagentTree;
    undoCheckpoint @7 :UndoCheckpoint;
    dictationStatus @8 :DictationStatus;
    connectionHealth @9 :ConnectionHealth;
    extensionWidget @10 :ExtensionWidget;
    systemNotice @11 :SystemNotice;
  }
}

struct Markdown {
  text @0 :Text $maxLen(60000);
  meta @1 :Text $optional $maxLen(128);
}

struct Thinking {
  text @0 :Text $maxLen(60000);
  collapsed @1 :Bool;
  hasDurationMs @2 :Bool;
  durationMs @3 :UInt32;
  meta @4 :Text $optional $maxLen(128);
}

struct ToolCallCard {
  callId @0 :Text $maxLen(128);
  toolName @1 :Text $maxLen(128);
  status @2 :ToolStatus;
  summary @3 :Text $maxLen(1024);
  inputPreview @4 :Text $optional $maxLen(8192);
  outputPreview @5 :Text $optional $maxLen(16384);
  hasExitCode @6 :Bool;
  exitCode @7 :Int32;
  hasDurationMs @8 :Bool;
  durationMs @9 :UInt32;
  meta @10 :Text $optional $maxLen(128);
}

struct DiffHunk {
  path @0 :Text $maxLen(1024);
  oldStart @1 :UInt32;
  oldLines @2 :UInt32;
  newStart @3 :UInt32;
  newLines @4 :UInt32;
  unified @5 :Text $maxLen(32768);
  language @6 :Text $optional $maxLen(32);
}

struct ImageRef {
  blobId @0 :Data $fixedLen(32);
  mime @1 :Text $maxLen(64);
  width @2 :UInt32;
  height @3 :UInt32;
  byteLen @4 :UInt64;
  alt @5 :Text $optional $maxLen(1024);
}

struct ApprovalCard {
  approvalId @0 :Data $fixedLen(16);
  title @1 :Text $maxLen(256);
  detail @2 :Text $maxLen(8192);
  risk @3 :RiskLevel;
  toolName @4 :Text $optional $maxLen(128);
  hasDecision @5 :Bool;
  decision @6 :ApprovalDecision;
  hasExpiresAtMs @7 :Bool;
  expiresAtMs @8 :UInt64;
}

struct SubagentNode {
  agentId @0 :Data $fixedLen(16);
  parentId @1 :Data $fixedLen(16) $optional;
  name @2 :Text $maxLen(128);
  state @3 :TurnState;
  summary @4 :Text $optional $maxLen(512);
  model @5 :Text $optional $maxLen(64);
}

struct SubagentTree {
  nodes @0 :List(SubagentNode) $maxCount(48);
}

struct UndoCheckpoint {
  checkpointId @0 :Data $fixedLen(16);
  label @1 :Text $maxLen(256);
  createdAtMs @2 :UInt64;
  filesChanged @3 :UInt32;
  canRedo @4 :Bool;
}

struct DictationStatus {
  state @0 :DictationState;
  elapsedMs @1 :UInt32;
  partialText @2 :Text $optional $maxLen(4096);
}

struct ConnectionHealth {
  state @0 :HealthState;
  rttMs @1 :UInt32;
  viaRelay @2 :Bool;
  detail @3 :Text $optional $maxLen(512);
}

struct ExtensionWidget {
  extensionId @0 :Text $maxLen(128);
  widgetType @1 :Text $maxLen(64);
  version @2 :UInt32;
  contentType @3 :Text $maxLen(64);
  payload @4 :Data $maxLen(16384);
}

struct SystemNotice {
  level @0 :NoticeLevel;
  text @1 :Text $maxLen(60000);
  code @2 :Text $optional $maxLen(64);
}

struct PlanItem {
  itemId @0 :Data $fixedLen(16);
  content @1 :Text $maxLen(500);
  status @2 :PlanItemStatus;
}

struct SearchHit {
  sessionId @0 :Data $fixedLen(16);
  title @1 :Text $maxLen(256);
  snippet @2 :Text $maxLen(1024);
  updatedAtMs @3 :UInt64;
  score @4 :UInt32;
}

# ---- Client -> daemon commands (kinds 1..31) ------------------------------------------------

struct Hello $kind(1) $lane(l0Control) $direction(clientToDaemon) {
  protoMin @0 :UInt16 = 2;
  protoMax @1 :UInt16 = 2;
  platform @2 :Platform;
  clientVersion @3 :Text $maxLen(64);
  renderCaps @4 :UInt32;
  deviceName @5 :Text $optional $maxLen(128);
  resumeToken @6 :Data $optional $maxLen(64);
  hasLastEventSeq @7 :Bool;
  lastEventSeq @8 :UInt64;
}

struct SubscribeSession $kind(2) $lane(l0Control) $direction(clientToDaemon) {
  sessionId @0 :Data $fixedLen(16);
  wantSnapshot @1 :Bool = true;
  hasFromSeq @2 :Bool;
  fromSeq @3 :UInt64;
  # Newest blocks to send, 0 for all. `SnapshotBegin.olderSeq` says where the page before starts;
  # asking with it as `beforeSeq` gets that page, marked `older`, and leaves the subscription alone.
  maxBlocks @4 :UInt32;
  beforeSeq @5 :UInt64;
}

struct FocusSession $kind(3) $lane(l0Control) $direction(clientToDaemon) {
  sessionId @0 :Data $fixedLen(16);
}

struct SendPrompt $kind(4) $lane(l1Focused) $direction(clientToDaemon) $mutating {
  clientCmdId @0 :Data $fixedLen(16) $uuidV7;
  sessionId @1 :Data $fixedLen(16);
  text @2 :Text $maxLen(60000);
  attachments @3 :List(Data) $fixedLen(32) $maxCount(16);
}

struct SteerTurn $kind(5) $lane(l0Control) $direction(clientToDaemon) $mutating {
  clientCmdId @0 :Data $fixedLen(16) $uuidV7;
  sessionId @1 :Data $fixedLen(16);
  turnId @2 :UInt64;
  text @3 :Text $maxLen(60000);
}

struct CancelTurn $kind(6) $lane(l0Control) $direction(clientToDaemon) $mutating {
  clientCmdId @0 :Data $fixedLen(16) $uuidV7;
  sessionId @1 :Data $fixedLen(16);
  hasTurnId @2 :Bool;
  turnId @3 :UInt64;
}

struct ApproveAction $kind(7) $lane(l0Control) $direction(clientToDaemon) $mutating {
  clientCmdId @0 :Data $fixedLen(16) $uuidV7;
  sessionId @1 :Data $fixedLen(16);
  approvalId @2 :Data $fixedLen(16);
  decision @3 :ApprovalDecision;
  confirmationToken @4 :Data $minLen(16) $maxLen(256);
  note @5 :Text $optional $maxLen(1024);
}

struct AnswerQuestion $kind(8) $lane(l1Focused) $direction(clientToDaemon) $mutating {
  clientCmdId @0 :Data $fixedLen(16) $uuidV7;
  sessionId @1 :Data $fixedLen(16);
  questionId @2 :Data $fixedLen(16);
  answer @3 :Text $maxLen(16384);
  hasChoiceIndex @4 :Bool;
  choiceIndex @5 :UInt16;
}

struct ProvideSecret $kind(9) $lane(l0Control) $direction(clientToDaemon) $mutating {
  clientCmdId @0 :Data $fixedLen(16) $uuidV7;
  sessionId @1 :Data $fixedLen(16);
  requestId @2 :Data $fixedLen(16);
  secret @3 :Data $maxLen(8192);
  remember @4 :Bool;
}

struct UndoTo $kind(10) $lane(l1Focused) $direction(clientToDaemon) $mutating {
  clientCmdId @0 :Data $fixedLen(16) $uuidV7;
  sessionId @1 :Data $fixedLen(16);
  checkpointId @2 :Data $fixedLen(16);
}

struct RedoTo $kind(11) $lane(l1Focused) $direction(clientToDaemon) $mutating {
  clientCmdId @0 :Data $fixedLen(16) $uuidV7;
  sessionId @1 :Data $fixedLen(16);
  checkpointId @2 :Data $fixedLen(16);
}

struct ForkSession $kind(12) $lane(l1Focused) $direction(clientToDaemon) $mutating {
  clientCmdId @0 :Data $fixedLen(16) $uuidV7;
  sessionId @1 :Data $fixedLen(16);
  fromCheckpoint @2 :Data $fixedLen(16) $optional;
  title @3 :Text $optional $maxLen(256);
}

struct SpawnSubagent $kind(13) $lane(l1Focused) $direction(clientToDaemon) $mutating {
  clientCmdId @0 :Data $fixedLen(16) $uuidV7;
  sessionId @1 :Data $fixedLen(16);
  taskName @2 :Text $maxLen(128);
  prompt @3 :Text $maxLen(32768);
  parentAgentId @4 :Data $fixedLen(16) $optional;
  model @5 :Text $optional $maxLen(64);
}

struct ControlGoal $kind(14) $lane(l1Focused) $direction(clientToDaemon) $mutating {
  clientCmdId @0 :Data $fixedLen(16) $uuidV7;
  sessionId @1 :Data $fixedLen(16);
  action @2 :GoalAction;
  objective @3 :Text $optional $maxLen(4096);
}

struct UpdatePlan $kind(15) $lane(l1Focused) $direction(clientToDaemon) $mutating {
  clientCmdId @0 :Data $fixedLen(16) $uuidV7;
  sessionId @1 :Data $fixedLen(16);
  expectedRevision @2 :UInt64;
  items @3 :List(PlanItem) $maxCount(64);
}

struct StartBlobUpload $kind(16) $lane(l3Bulk) $direction(clientToDaemon) $mutating {
  clientCmdId @0 :Data $fixedLen(16) $uuidV7;
  transferId @1 :Data $fixedLen(16);
  totalLen @2 :UInt64;
  sha256 @3 :Data $fixedLen(32);
  mime @4 :Text $maxLen(128);
  name @5 :Text $optional $maxLen(256);
}

struct BlobChunkCmd $kind(17) $lane(l3Bulk) $direction(clientToDaemon) $mutating {
  clientCmdId @0 :Data $fixedLen(16) $uuidV7;
  transferId @1 :Data $fixedLen(16);
  offset @2 :UInt64;
  data @3 :Data $maxLen(4000);
}

struct FinishBlobUpload $kind(18) $lane(l3Bulk) $direction(clientToDaemon) $mutating {
  clientCmdId @0 :Data $fixedLen(16) $uuidV7;
  transferId @1 :Data $fixedLen(16);
}

struct RequestBlob $kind(19) $lane(l3Bulk) $direction(clientToDaemon) {
  transferId @0 :Data $fixedLen(16);
  blobId @1 :Data $fixedLen(32);
  offset @2 :UInt64;
  hasMaxLen @3 :Bool;
  maxLen @4 :UInt64;
}

struct TranscribeAudio $kind(20) $lane(l1Focused) $direction(clientToDaemon) $mutating {
  clientCmdId @0 :Data $fixedLen(16) $uuidV7;
  audioBlobId @1 :Data $fixedLen(32);
  mime @2 :Text $maxLen(64);
  sessionId @3 :Data $fixedLen(16) $optional;
  language @4 :Text $optional $maxLen(16);
}

struct CaptureInject $kind(21) $lane(l1Focused) $direction(clientToDaemon) $mutating {
  clientCmdId @0 :Data $fixedLen(16) $uuidV7;
  sessionId @1 :Data $fixedLen(16);
  kind @2 :CaptureKind;
  blobId @3 :Data $fixedLen(32) $optional;
  text @4 :Text $optional $maxLen(16384);
  caption @5 :Text $optional $maxLen(1024);
}

struct InvokeExtension $kind(22) $lane(l1Focused) $direction(clientToDaemon) $mutating {
  clientCmdId @0 :Data $fixedLen(16) $uuidV7;
  extensionId @1 :Text $maxLen(128);
  action @2 :Text $maxLen(128);
  payload @3 :Data $maxLen(16384);
  sessionId @4 :Data $fixedLen(16) $optional;
}

struct RegisterPushToken $kind(23) $lane(l0Control) $direction(clientToDaemon) $mutating {
  clientCmdId @0 :Data $fixedLen(16) $uuidV7;
  provider @1 :PushProvider;
  token @2 :Data $maxLen(4096);
  appId @3 :Text $maxLen(256);
  sandbox @4 :Bool;
}

struct GrantCredit $kind(24) $lane(l0Control) $direction(clientToDaemon) {
  lane @0 :Lane;
  creditBytes @1 :UInt32;
  creditFrames @2 :UInt32;
}

struct Ping $kind(25) $lane(l0Control) $direction(clientToDaemon) {
  nonce @0 :UInt64;
  sentAtMs @1 :UInt64;
}

struct CreateSession $kind(26) $lane(l1Focused) $direction(clientToDaemon) $mutating {
  clientCmdId @0 :Data $fixedLen(16) $uuidV7;
  cwd @1 :Text $maxLen(1024);
  title @2 :Text $optional $maxLen(256);
  provider @3 :Text $optional $maxLen(64);
  model @4 :Text $optional $maxLen(64);
  effort @5 :Text $optional $maxLen(16);
}

struct ListSessions $kind(27) $lane(l0Control) $direction(clientToDaemon) {
  limit @0 :UInt32 = 50;
  cursor @1 :UInt64;
  includeArchived @2 :Bool;
  query @3 :Text $optional $maxLen(1024);
}

struct ConfigureSession $kind(28) $lane(l0Control) $direction(clientToDaemon) $mutating {
  clientCmdId @0 :Data $fixedLen(16) $uuidV7;
  sessionId @1 :Data $fixedLen(16);
  provider @2 :Text $optional $maxLen(64);
  model @3 :Text $optional $maxLen(64);
  effort @4 :Text $optional $maxLen(16);
  title @5 :Text $optional $maxLen(256);
  hasArchived @6 :Bool;
  archived @7 :Bool;
}

struct UnsubscribeSession $kind(29) $lane(l0Control) $direction(clientToDaemon) {
  sessionId @0 :Data $fixedLen(16);
}

struct SearchSessions $kind(30) $lane(l1Focused) $direction(clientToDaemon) {
  requestId @0 :Data $fixedLen(16);
  query @1 :Text $maxLen(1024);
  limit @2 :UInt32 = 20;
}

struct TokenRefresh $kind(31) $lane(l0Control) $direction(clientToDaemon) {
  dpopToken @0 :Text $maxLen(6400);
}

# ---- Daemon -> client events (kinds 64..81) -------------------------------------------------

struct Welcome $kind(64) $lane(l0Control) $direction(daemonToClient) {
  protoVersion @0 :UInt16 = 2;
  serverVersion @1 :Text $maxLen(64);
  hostId @2 :Data $fixedLen(16);
  daemonEpoch @3 :UInt64;
  heartbeatMs @4 :UInt32 = 15000;
  initialCreditBytes @5 :UInt32;
  renderCaps @6 :UInt32;
  resumeToken @7 :Data $optional $maxLen(64);
}

struct SessionSummary $kind(65) $lane(l2BgSummary) $direction(daemonToClient) {
  sessionId @0 :Data $fixedLen(16);
  title @1 :Text $maxLen(256);
  state @2 :TurnState;
  updatedAtMs @3 :UInt64;
  unread @4 :UInt32;
  pendingApprovals @5 :UInt16;
  archived @6 :Bool;
  preview @7 :Text $optional $maxLen(512);
  cwd @8 :Text $optional $maxLen(1024);
  model @9 :Text $optional $maxLen(64);
  latestText @10 :Text $optional $maxLen(512);
  latestFromUser @11 :Bool;
  turnAtMs @12 :UInt64;
  effort @13 :Text $optional $maxLen(32);
  speed @14 :Text $optional $maxLen(32);
  needsAttention @15 :Bool;
  attentionReason @16 :Text $optional $maxLen(256);
  runningSubagents @17 :UInt16;
  waitingSubagents @18 :UInt16;
}

struct RenderBlockDelta $kind(66) $lane(l1Focused) $direction(daemonToClient) {
  sessionId @0 :Data $fixedLen(16);
  blockId @1 :UInt64;
  seq @2 :UInt64;
  op @3 :DeltaOp;
  text @4 :Text $optional $maxLen(8192);
  block @5 :RenderBlock $optional;
  hasToolStatus @6 :Bool;
  toolStatus @7 :ToolStatus;
}

struct RenderBlockCommit $kind(67) $lane(l1Focused) $direction(daemonToClient) {
  sessionId @0 :Data $fixedLen(16);
  blockId @1 :UInt64;
  seq @2 :UInt64;
  turnId @3 :UInt64;
  block @4 :RenderBlock;
  createdAtMs @5 :UInt64;
}

struct SnapshotBegin $kind(68) $lane(l1Focused) $direction(daemonToClient) {
  sessionId @0 :Data $fixedLen(16);
  snapshotId @1 :UInt32;
  blockCount @2 :UInt32;
  baseSeq @3 :UInt64;
  olderSeq @4 :UInt64;
  older @5 :Bool;
}

struct SnapshotChunk $kind(69) $lane(l1Focused) $direction(daemonToClient) {
  sessionId @0 :Data $fixedLen(16);
  snapshotId @1 :UInt32;
  index @2 :UInt32;
  blockId @3 :UInt64;
  seq @4 :UInt64;
  block @5 :RenderBlock;
  createdAtMs @6 :UInt64;
}

struct SnapshotEnd $kind(70) $lane(l1Focused) $direction(daemonToClient) {
  sessionId @0 :Data $fixedLen(16);
  snapshotId @1 :UInt32;
  lastSeq @2 :UInt64;
}

struct ResyncRequired $kind(71) $lane(l0Control) $direction(daemonToClient) {
  reason @0 :ResyncReason;
  lastGoodSeq @1 :UInt64;
  sessionId @2 :Data $fixedLen(16) $optional;
}

struct ApprovalRequested $kind(72) $lane(l0Control) $direction(daemonToClient) {
  sessionId @0 :Data $fixedLen(16);
  approvalId @1 :Data $fixedLen(16);
  turnId @2 :UInt64;
  title @3 :Text $maxLen(256);
  detail @4 :Text $maxLen(8192);
  risk @5 :RiskLevel;
  confirmationToken @6 :Data $minLen(16) $maxLen(256);
  expiresAtMs @7 :UInt64;
  toolName @8 :Text $optional $maxLen(128);
}

struct TurnStateChanged $kind(73) $lane(l0Control) $direction(daemonToClient) {
  sessionId @0 :Data $fixedLen(16);
  turnId @1 :UInt64;
  state @2 :TurnState;
  detail @3 :Text $optional $maxLen(1024);
}

struct SubagentTreeDelta $kind(74) $lane(l2BgSummary) $direction(daemonToClient) {
  sessionId @0 :Data $fixedLen(16);
  upserts @1 :List(SubagentNode) $maxCount(32);
  removed @2 :List(Data) $fixedLen(16) $maxCount(64);
}

struct BlobChunkEvt $kind(75) $lane(l3Bulk) $direction(daemonToClient) {
  transferId @0 :Data $fixedLen(16);
  offset @1 :UInt64;
  totalLen @2 :UInt64;
  data @3 :Data $maxLen(4000);
}

struct TranscriptResult $kind(76) $lane(l1Focused) $direction(daemonToClient) {
  clientCmdId @0 :Data $fixedLen(16) $uuidV7;
  text @1 :Text $maxLen(16384);
  isFinal @2 :Bool;
  confidenceBp @3 :UInt16;
  language @4 :Text $optional $maxLen(16);
}

struct CommandAck $kind(77) $lane(l0Control) $direction(daemonToClient) {
  clientCmdId @0 :Data $fixedLen(16) $uuidV7;
  status @1 :AckStatus;
  appliedSeq @2 :UInt64;
  resultId @3 :Data $fixedLen(16) $optional;
  hasErrorCode @4 :Bool;
  errorCode @5 :UInt16;
  message @6 :Text $optional $maxLen(1024);
}

struct PushWakeEvent $kind(78) $lane(l0Control) $direction(daemonToClient) {
  reason @0 :WakeReason;
  badge @1 :UInt32;
  sessionId @2 :Data $fixedLen(16) $optional;
  collapseKey @3 :Text $optional $maxLen(64);
}

struct Pong $kind(79) $lane(l0Control) $direction(daemonToClient) {
  nonce @0 :UInt64;
  echoSentAtMs @1 :UInt64;
  serverTimeMs @2 :UInt64;
}

struct ProtocolError $kind(80) $lane(l0Control) $direction(daemonToClient) {
  code @0 :ErrorCode;
  fatal @1 :Bool;
  message @2 :Text $maxLen(1024);
  hasOffendingKind @3 :Bool;
  offendingKind @4 :UInt8;
  clientCmdId @5 :Data $fixedLen(16) $optional;
}

struct SearchResults $kind(81) $lane(l1Focused) $direction(daemonToClient) {
  requestId @0 :Data $fixedLen(16);
  hits @1 :List(SearchHit) $maxCount(100);
  total @2 :UInt32;
}
