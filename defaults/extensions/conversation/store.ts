import { signal } from "nsh";
import {
  agent,
  call,
  onCleanup,
  onHostEvent,
  workspace,
  type PanelStorage,
} from "ewe";
import type {
  AgentAttachmentInput,
  AgentCommandOption,
  AgentEffortOption,
  AgentExecutionMode,
  AgentModelOption,
  AgentProfileItem,
  BotItem,
  ChatMessage,
  Conversation,
  ConversationFamilyOption,
  DirEntry,
  InvokedCommand,
  InvokedSkill,
  LoneWolfPolicy,
  LoneWolfState,
  MachineItem,
  PendingPermission,
  PendingAttachment,
  ProjectItem,
  QueuedMessage,
  ResolvedModelProvenance,
  SlashCommandItem,
  SubagentRunSummary,
  TaskCheckpointEntry,
} from "./types";

function setIfChanged<T>(sig: { (): T; set(v: T): void }, next: T): boolean {
  if (sig() === next) return false;
  sig.set(next);
  return true;
}

function sameJson(a: unknown, b: unknown): boolean {
  return JSON.stringify(a) === JSON.stringify(b);
}

function sameMessages(prev: ChatMessage[], next: ChatMessage[]): boolean {
  if (prev.length !== next.length) return false;
  for (let i = 0; i < prev.length; i++) {
    const a = prev[i];
    const b = next[i];
    if (
      a.id !== b.id ||
      a.role !== b.role ||
      (a.level ?? null) !== (b.level ?? null) ||
      a.content !== b.content ||
      (a.thinking ?? null) !== (b.thinking ?? null) ||
      (a.thinking_duration_ms ?? null) !== (b.thinking_duration_ms ?? null) ||
      (a.bot_tag ?? null) !== (b.bot_tag ?? null) ||
      (a.turn_id ?? null) !== (b.turn_id ?? null) ||
      JSON.stringify(a.attachments ?? []) !== JSON.stringify(b.attachments ?? []) ||
      JSON.stringify(a.invoked_skills ?? []) !== JSON.stringify(b.invoked_skills ?? []) ||
      JSON.stringify(a.invoked_command ?? null) !== JSON.stringify(b.invoked_command ?? null) ||
      JSON.stringify(a.handoff_record ?? null) !== JSON.stringify(b.handoff_record ?? null)
    ) {
      return false;
    }
    const as = a.steps ?? [];
    const bs = b.steps ?? [];
    if (as.length !== bs.length) return false;
    for (let j = 0; j < as.length; j++) {
      if (
        as[j].label !== bs[j].label ||
        as[j].status !== bs[j].status ||
        as[j].target !== bs[j].target ||
        as[j].command !== bs[j].command ||
        as[j].output !== bs[j].output ||
        as[j].detail !== bs[j].detail ||
        JSON.stringify(as[j].link ?? null) !== JSON.stringify(bs[j].link ?? null)
      ) {
        return false;
      }
    }
  }
  return true;
}

export const MAX_ATTACHMENT_BYTES = 10 * 1024 * 1024;
export const MAX_TOTAL_ATTACHMENT_BYTES = 20 * 1024 * 1024;
export const MAX_PENDING_ATTACHMENTS = 10;

let attachmentSeq = 0;

export function toBase64(bytes: Uint8Array): string {
  const table = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  let out = "";
  for (let i = 0; i < bytes.length; i += 3) {
    const b0 = bytes[i];
    const b1 = i + 1 < bytes.length ? bytes[i + 1] : 0;
    const b2 = i + 2 < bytes.length ? bytes[i + 2] : 0;
    const n = (b0 << 16) | (b1 << 8) | b2;
    out += table[(n >> 18) & 63];
    out += table[(n >> 12) & 63];
    out += i + 1 < bytes.length ? table[(n >> 6) & 63] : "=";
    out += i + 2 < bytes.length ? table[n & 63] : "=";
  }
  return out;
}

export function resolveProfileModels(
  profiles: AgentProfileItem[],
  profileId: string | null,
): AgentModelOption[] {
  const matched = profileId
    ? profiles.find((p) => p.profile_id === profileId)
    : profiles.find((p) => p.available && p.auth_status === "ready") ??
      profiles.find((p) => p.available);
  return Array.isArray(matched?.available_models) ? matched.available_models : [];
}

export function createConversationStore(options: {
  sideSlotId?: string;
  conversationId?: string;
  projectId?: string;
  boundScope?: "chat" | "code" | "ewe";
  storage: PanelStorage;
}) {
  const sideSlotId = options.sideSlotId || "workspace-side";
  const storage = options.storage;
  const currentScope = (): "chat" | "code" | "ewe" =>
    options.boundScope ?? workspace.mode();
  const navigatorHidden = signal(false);

  const conversationId = signal<string>(
    options.conversationId ||
      (options.boundScope
        ? agent.activeConversationIdForScope(options.boundScope)
        : agent.activeConversationId()) ||
      "session-1",
  );
  const title = signal<string>("");
  const threadType = signal<string>("");
  const branch = signal<string>("main");
  const permissionMode = signal<string>("ask");
  const useWorktree = signal<boolean>(false);
  const turnState = signal<string | null>(null);
  const activeTurnId = signal<string | null>(null);
  const turnElapsedMs = signal<number>(0);
  const contextTokens = signal<number>(0);
  const inputTokens = signal<number>(0);
  const outputTokens = signal<number>(0);
  const cacheReadTokens = signal<number>(0);
  const cacheWriteTokens = signal<number>(0);
  const contextWindow = signal<number>(200_000);
  const executionMode = signal<AgentExecutionMode>("standard");
  const loneWolfPolicy = signal<LoneWolfPolicy | null>(null);
  const loneWolfState = signal<LoneWolfState | null>(null);
  const handoffBusy = signal<boolean>(false);
  const handoffError = signal<string | null>(null);
  const subagentRuns = signal<SubagentRunSummary[]>([]);
  const sessionsList = signal<Conversation[]>(agent.sessions());
  const cancelNotice = signal<string | null>(null);
  const diffAdded = signal<number>(0);
  const diffRemoved = signal<number>(0);
  const sessionAvailableModels = signal<AgentModelOption[]>([]);
  const sessionAvailableEfforts = signal<AgentEffortOption[]>([]);
  const sessionAvailableCommands = signal<AgentCommandOption[]>([]);
  const slashCommands = signal<SlashCommandItem[]>([]);
  const untrustedWorkspaceSkills = signal<boolean>(false);
  const catalogEffortsByProfile = signal<Record<string, AgentEffortOption[]>>({});
  const modelFamilies = signal<ConversationFamilyOption[]>([]);
  const messages = signal<ChatMessage[]>([]);
  const messageCount = signal<number>(0);
  const pendingPermissions = signal<PendingPermission[]>([]);
  const hasMessages = signal<boolean>(false);
  const showWaitingIndicator = signal<boolean>(false);
  const workerUpdateAvailable = signal<boolean>(false);
  const workerUpdating = signal<boolean>(false);
  const workerUpdateError = signal<string | null>(null);
  const taskCheckpoints = signal<TaskCheckpointEntry[]>([]);
  const resumingTaskId = signal<string | null>(null);

  const projects = signal<ProjectItem[]>([]);
  const bots = signal<BotItem[]>([]);
  const machines = signal<MachineItem[]>([
    { machine_id: "local", name: "This computer", online: true, is_local: true },
  ]);
  const localMachineId = signal<string>("local");
  const agentProfiles = signal<AgentProfileItem[]>(agent.profiles() as AgentProfileItem[]);
  const localDirs = signal<DirEntry[]>([]);

  const selectedMachineId = signal<string | null>(null);
  const selectedProfileId = signal<string | null>(null);
  const selectedCwd = signal<string | null>(null);
  const selectedProjectId = signal<string | null>(options.projectId || null);
  const selectedBotTag = signal<string | null>(null);
  const selectedModelFamily = signal<string | null>(null);
  const pinnedModel = signal<string | null>(null);
  const effortOverride = signal<string | null>(null);
  const lastModelProvenance = signal<ResolvedModelProvenance | null>(null);
  const selectedModel = signal<string | null>(null);
  const selectedEffort = signal<string | null>(null);

  const draft = signal("");
  const sendingByConv = signal<Record<string, number>>({});
  const isConvSending = (cid: string) => (sendingByConv()[cid] ?? 0) > 0;
  const sending = () => isConvSending(conversationId());
  const beginSending = (cid: string) => {
    sendingByConv.update((prev) => ({ ...prev, [cid]: (prev[cid] ?? 0) + 1 }));
  };
  const endSending = (cid: string) => {
    sendingByConv.update((prev) => {
      const nextCount = (prev[cid] ?? 0) - 1;
      if (nextCount <= 0) {
        const { [cid]: _removed, ...rest } = prev;
        return rest;
      }
      return { ...prev, [cid]: nextCount };
    });
  };
  const queuedByConv = signal<Record<string, QueuedMessage[]>>({});

  const pendingAttachments = signal<PendingAttachment[]>([]);
  const attachmentsByConv: Record<string, PendingAttachment[]> = {};
  const activeSkills = signal<InvokedSkill[]>([]);
  const skillsByConv: Record<string, InvokedSkill[]> = {};
  const activeCommand = signal<InvokedCommand | null>(null);
  const commandByConv: Record<string, InvokedCommand | null> = {};

  const pasteNotice = signal<string | null>(null);
  let pasteNoticeTimer: ReturnType<typeof setTimeout> | null = null;
  let disposed = false;

  const showPasteNotice = (msg: string) => {
    if (disposed) return;
    pasteNotice.set(msg);
    if (pasteNoticeTimer !== null) clearTimeout(pasteNoticeTimer);
    pasteNoticeTimer = setTimeout(() => {
      pasteNoticeTimer = null;
      if (!disposed) pasteNotice.set(null);
    }, 4500);
  };
  const clearPasteNotice = () => {
    if (pasteNoticeTimer !== null) {
      clearTimeout(pasteNoticeTimer);
      pasteNoticeTimer = null;
    }
    if (!disposed) pasteNotice.set(null);
  };

  const DRAFT_STORAGE_KEY = "composer_drafts_v1";
  const MAX_STORED_DRAFTS = 32;
  let draftsByConv: Record<string, string> = {};
  let draftSaveTimer: ReturnType<typeof setTimeout> | null = null;
  let draftHydrated = false;
  let draftTouchedSinceInit = false;
  let draftDirty = false;

  const flushStoredDrafts = () => {
    if (draftSaveTimer !== null) {
      clearTimeout(draftSaveTimer);
      draftSaveTimer = null;
    }
    if (!draftDirty) return;
    draftDirty = false;
    const cleaned: Record<string, string> = {};
    const entries = Object.entries(draftsByConv).filter(([, v]) => v.length > 0);
    for (const [k, v] of entries.slice(-MAX_STORED_DRAFTS)) {
      cleaned[k] = v;
    }
    draftsByConv = cleaned;
    if (Object.keys(cleaned).length === 0) {
      void storage.remove(DRAFT_STORAGE_KEY).catch(() => {});
    } else {
      void storage.set(DRAFT_STORAGE_KEY, cleaned).catch(() => {});
    }
  };

  const scheduleDraftPersist = () => {
    draftDirty = true;
    if (draftSaveTimer !== null) clearTimeout(draftSaveTimer);
    draftSaveTimer = setTimeout(flushStoredDrafts, 250);
  };

  const setDraftText = (next: string, immediate = false) => {
    draftTouchedSinceInit = true;
    draft.set(next);
    const cid = conversationId();
    if (next.length > 0) {
      draftsByConv[cid] = next;
    } else {
      delete draftsByConv[cid];
    }
    draftDirty = true;
    if (immediate) {
      flushStoredDrafts();
    } else {
      scheduleDraftPersist();
    }
  };

  const hydrateDrafts = async () => {
    if (draftHydrated) return;
    draftHydrated = true;
    try {
      const stored = await storage.get(DRAFT_STORAGE_KEY);
      if (disposed) return;
      if (stored && typeof stored === "object" && !Array.isArray(stored)) {
        const merged: Record<string, string> = {};
        for (const [k, v] of Object.entries(stored)) {
          if (typeof v === "string" && v.length > 0) merged[k] = v;
        }
        for (const [k, v] of Object.entries(draftsByConv)) {
          if (v.length > 0) merged[k] = v;
        }
        draftsByConv = merged;
        if (!draftTouchedSinceInit && draft().length === 0) {
          const saved = draftsByConv[conversationId()];
          if (typeof saved === "string" && saved.length > 0) {
            draft.set(saved);
          }
        }
      }
    } catch {}
  };

  let threadScroll: any = null;
  let stickToBottom = true;
  let scrollRafId: number | null = null;
  let steering = false;
  let nextQueueSeq = 1;
  let trackedTurnKey: string | null = null;
  let turnStartedAt: number | null = null;
  let turnTimerId: ReturnType<typeof setInterval> | null = null;

  const stopTurnTimer = () => {
    if (turnTimerId !== null) {
      clearInterval(turnTimerId);
      turnTimerId = null;
    }
    trackedTurnKey = null;
    turnStartedAt = null;
    if (!disposed) setIfChanged(turnElapsedMs, 0);
  };

  const syncTurnTimer = (convId: string, running: boolean, curActiveTurnId: string | null) => {
    if (!running || disposed) {
      stopTurnTimer();
      return;
    }
    const key = `${convId}:${curActiveTurnId || "pending"}`;
    const sameConvPendingUpgrade =
      trackedTurnKey === `${convId}:pending` && Boolean(curActiveTurnId);
    if (turnStartedAt === null || (trackedTurnKey !== key && !sameConvPendingUpgrade)) {
      turnStartedAt = Date.now();
      setIfChanged(turnElapsedMs, 0);
    }
    trackedTurnKey = key;
    if (turnTimerId === null) {
      turnTimerId = setInterval(() => {
        if (!disposed && turnStartedAt !== null) {
          turnElapsedMs.set(Date.now() - turnStartedAt);
        }
      }, 1000);
    }
  };

  const isMainEweSession = (): boolean => {
    const tt = threadType().trim().toLowerCase();
    const bt = (selectedBotTag() || "").trim().replace(/^@/, "").toLowerCase();
    return tt === "ewe" || bt === "ewe";
  };

  const isRunning = () => sending() || turnState() === "running";
  const queuedMessages = () => queuedByConv()[conversationId()] ?? [];
  const activeTaskCheckpoints = () =>
    taskCheckpoints().filter((it) => it.checkpoint.conversationId === conversationId());
  const availableModels = () => {
    const live = sessionAvailableModels();
    return live.length > 0 ? live : resolveProfileModels(agentProfiles(), selectedProfileId());
  };
  const availableEfforts = (): AgentEffortOption[] => {
    const live = sessionAvailableEfforts();
    if (live.length > 0) return live;
    const byProf = catalogEffortsByProfile();
    const pid = selectedProfileId();
    if (pid && Array.isArray(byProf[pid]) && byProf[pid].length > 0) {
      return byProf[pid];
    }
    const readyProf =
      agentProfiles().find((p) => p.available && p.auth_status === "ready") ??
      agentProfiles().find((p) => p.available);
    if (readyProf && Array.isArray(byProf[readyProf.profile_id])) {
      return byProf[readyProf.profile_id];
    }
    const first = Object.values(byProf).find((arr) => arr.length > 0);
    return first ?? [];
  };
  const visibleModelFamilies = () => modelFamilies().filter((f) => !f.hidden);
  const effectiveFamilyId = (): string | null => {
    if (pinnedModel()) return null;
    if (selectedModelFamily()) return selectedModelFamily();
    const botTag = selectedBotTag();
    if (botTag) {
      const matched = bots().find((b) => b.tag.toLowerCase() === botTag.toLowerCase());
      if (matched?.model) return null;
      if (matched?.model_family) return matched.model_family;
    }
    return "default";
  };

  const scrollToBottom = (animated = false) => {
    if (!stickToBottom || disposed || !hasMessages()) return;
    if (scrollRafId !== null) return;
    scrollRafId = requestAnimationFrame(() => {
      scrollRafId = null;
      if (!disposed && stickToBottom && hasMessages()) {
        threadScroll?.scrollToEnd?.({ animated });
      }
    });
  };

  const attachThreadScroll = (el: any) => {
    threadScroll = el;
    if (el && stickToBottom) scrollToBottom(false);
  };

  const handleThreadScroll = (e: any) => {
    const contentH = e?.contentSize?.height ?? 0;
    const viewH = e?.size?.height ?? 0;
    const offsetY = e?.offset?.y ?? 0;
    if (contentH <= 0 || viewH <= 0) return;
    stickToBottom = contentH - offsetY - viewH <= 48;
  };

  const syncWaitingFlag = (
    msgs: ChatMessage[],
    curTurnState: string | null,
    curActiveTurnId: string | null,
    isSending = sending(),
  ) => {
    if (disposed) return;
    const running = isSending || curTurnState === "running";
    syncTurnTimer(conversationId(), running, curActiveTurnId);
    const last = msgs[msgs.length - 1];
    const hasActiveAssistant =
      Boolean(last) &&
      last.role === "assistant" &&
      (!curActiveTurnId || last.turn_id === curActiveTurnId);
    setIfChanged(showWaitingIndicator, running && !hasActiveAssistant);
  };

  const applyAgentState = (payload: any) => {
    if (disposed) return;
    if (Array.isArray(payload?.sessions)) {
      sessionsList.set(payload.sessions);
    }
    const conv: Partial<Conversation> | null =
      payload?.conversation ?? (payload?.id ? payload : null);
    if (!conv) return;

    const nextId = conv.id || conversationId();
    const prevId = conversationId();
    const switched = nextId !== prevId;
    const prevTurnState = turnState();
    if (switched) {
      const curDraft = draft();
      if (curDraft.length > 0) {
        draftsByConv[prevId] = curDraft;
      } else {
        delete draftsByConv[prevId];
      }
      const curAtts = pendingAttachments();
      if (curAtts.length > 0) {
        attachmentsByConv[prevId] = curAtts;
      } else {
        delete attachmentsByConv[prevId];
      }
      const curSkills = activeSkills();
      if (curSkills.length > 0) {
        skillsByConv[prevId] = curSkills;
      } else {
        delete skillsByConv[prevId];
      }
      const curCmd = activeCommand();
      if (curCmd) {
        commandByConv[prevId] = curCmd;
      } else {
        delete commandByConv[prevId];
      }
      flushStoredDrafts();
      cancelNotice.set(null);
    }
    setIfChanged(conversationId, nextId);
    if (switched) {
      draft.set(draftsByConv[nextId] ?? "");
      const restoredAtts = attachmentsByConv[nextId] ?? [];
      delete attachmentsByConv[nextId];
      pendingAttachments.set(restoredAtts);
      const restoredSkills = skillsByConv[nextId] ?? [];
      delete skillsByConv[nextId];
      activeSkills.set(restoredSkills);
      const restoredCmd = commandByConv[nextId] ?? null;
      delete commandByConv[nextId];
      activeCommand.set(restoredCmd);
      clearPasteNotice();
    }
    setIfChanged(title, conv.title || "");
    if (switched || conv.thread_type !== undefined) {
      setIfChanged(threadType, conv.thread_type || "");
    }
    setIfChanged(branch, conv.branch || "main");
    setIfChanged(permissionMode, conv.permission_mode || "manual");
    const nextTurnState = conv.turn_state ?? null;
    const nextActiveTurnId = conv.active_turn_id ?? null;
    setIfChanged(turnState, nextTurnState);
    setIfChanged(activeTurnId, nextActiveTurnId);
    setIfChanged(contextTokens, conv.context_tokens ?? 0);
    setIfChanged(inputTokens, conv.input_tokens ?? 0);
    setIfChanged(outputTokens, conv.output_tokens ?? 0);
    setIfChanged(cacheReadTokens, conv.cache_read_tokens ?? 0);
    setIfChanged(cacheWriteTokens, conv.cache_write_tokens ?? 0);
    setIfChanged(
      contextWindow,
      typeof conv.context_window === "number" && conv.context_window > 0
        ? conv.context_window
        : 200_000,
    );
    const nextRuns = conv.subagent_runs ?? [];
    if (!sameJson(subagentRuns(), nextRuns)) {
      subagentRuns.set(nextRuns);
    }
    setIfChanged(diffAdded, conv.diff_added ?? 0);
    setIfChanged(diffRemoved, conv.diff_removed ?? 0);

    const nextAvailModels =
      conv.available_models !== undefined ? conv.available_models : switched ? [] : undefined;
    if (nextAvailModels !== undefined && !sameJson(sessionAvailableModels(), nextAvailModels)) {
      sessionAvailableModels.set(nextAvailModels);
    }
    const nextAvailEfforts =
      conv.available_efforts !== undefined ? conv.available_efforts : switched ? [] : undefined;
    if (nextAvailEfforts !== undefined && !sameJson(sessionAvailableEfforts(), nextAvailEfforts)) {
      sessionAvailableEfforts.set(nextAvailEfforts);
    }
    const nextAvailCommands =
      conv.available_commands !== undefined ? conv.available_commands : switched ? [] : undefined;
    if (
      nextAvailCommands !== undefined &&
      !sameJson(sessionAvailableCommands(), nextAvailCommands)
    ) {
      sessionAvailableCommands.set(nextAvailCommands);
    }

    if (switched || conv.project_id !== undefined) {
      setIfChanged(selectedProjectId, conv.project_id || null);
    }
    if (switched || conv.active_bot_tag !== undefined) {
      setIfChanged(selectedBotTag, conv.active_bot_tag || null);
    }
    if (switched || conv.machine_id !== undefined) {
      setIfChanged(
        selectedMachineId,
        conv.machine_id && conv.machine_id !== localMachineId() ? conv.machine_id : null,
      );
    }
    if (switched || conv.profile_id !== undefined) {
      setIfChanged(selectedProfileId, conv.profile_id || null);
    }
    if (switched || conv.cwd !== undefined) {
      setIfChanged(selectedCwd, conv.cwd || null);
    }
    if (switched || conv.model_family !== undefined) {
      setIfChanged(selectedModelFamily, conv.model_family || null);
    }
    if (switched || conv.pinned_model !== undefined) {
      setIfChanged(pinnedModel, conv.pinned_model || null);
    }
    if (switched || conv.effort_override !== undefined) {
      setIfChanged(effortOverride, conv.effort_override || null);
    }
    if (switched || conv.last_model_provenance !== undefined) {
      const nextProv = conv.last_model_provenance ?? null;
      if (!sameJson(lastModelProvenance(), nextProv)) {
        lastModelProvenance.set(nextProv);
      }
    }
    if (switched || conv.model !== undefined) {
      setIfChanged(selectedModel, conv.model || null);
    }
    if (switched || conv.effort !== undefined) {
      setIfChanged(selectedEffort, conv.effort || null);
    }
    const nextExecMode: AgentExecutionMode =
      conv.execution_mode === "lonewolf" ? "lonewolf" : "standard";
    setIfChanged(executionMode, nextExecMode);
    const nextLwPolicy = conv.lone_wolf_policy ?? null;
    if (switched || !sameJson(loneWolfPolicy(), nextLwPolicy)) {
      loneWolfPolicy.set(nextLwPolicy);
    }
    const nextLwState = conv.lone_wolf_state ?? null;
    if (switched || !sameJson(loneWolfState(), nextLwState)) {
      loneWolfState.set(nextLwState);
    }

    const nextPerms = conv.pending_permissions ?? [];
    if (!sameJson(pendingPermissions(), nextPerms)) {
      pendingPermissions.set(nextPerms);
    }

    const nextMsgs = conv.messages ?? [];
    const msgsChanged = switched || !sameMessages(messages(), nextMsgs);
    if (msgsChanged) {
      messages.set(nextMsgs);
      setIfChanged(messageCount, nextMsgs.length);
      setIfChanged(hasMessages, nextMsgs.length > 0);
      if (nextMsgs.length === 0) threadScroll = null;
    }
    syncWaitingFlag(nextMsgs, nextTurnState, nextActiveTurnId);

    if (switched) stickToBottom = true;
    if ((switched || msgsChanged) && nextMsgs.length > 0) scrollToBottom(false);

    if (
      !switched &&
      !steering &&
      !isConvSending(nextId) &&
      prevTurnState === "running" &&
      nextTurnState !== "running"
    ) {
      drainNextQueued(nextId);
    }
  };

  const loadMachines = async () => {
    try {
      const res = await call<any>("v1.machines.list", {});
      if (disposed) return;
      if (res?.local_machine_id) setIfChanged(localMachineId, res.local_machine_id);
      if (Array.isArray(res?.items) && res.items.length > 0) {
        machines.set(res.items);
      }
    } catch {}
  };

  const loadProfiles = async (machineId?: string | null, refreshFlag = false) => {
    try {
      const target = machineId && machineId !== localMachineId() ? machineId : undefined;
      const res = await agent.listProfiles({
        machine: target,
        refresh: refreshFlag,
      });
      if (!disposed && Array.isArray(res?.items)) agentProfiles.set(res.items);
    } catch {}
  };

  const loadModelFamilies = async () => {
    try {
      const targetMachine =
        selectedMachineId() && selectedMachineId() !== localMachineId()
          ? selectedMachineId()
          : undefined;
      const res = await call<any>("v1.model_families.list", {
        machineId: targetMachine,
        profileId: selectedProfileId() || undefined,
        projectId: selectedProjectId() || undefined,
        cwd: selectedCwd() || undefined,
      });
      if (disposed) return;
      if (Array.isArray(res?.items) && !sameJson(modelFamilies(), res.items)) {
        modelFamilies.set(res.items);
      }
      if (Array.isArray(res?.profiles)) {
        const nextMap: Record<string, AgentEffortOption[]> = {};
        for (const p of res.profiles) {
          if (p?.profileId && Array.isArray(p.availableEfforts) && p.availableEfforts.length > 0) {
            nextMap[p.profileId] = p.availableEfforts;
          }
        }
        if (!sameJson(catalogEffortsByProfile(), nextMap)) {
          catalogEffortsByProfile.set(nextMap);
        }
      }
    } catch {}
  };

  const loadLocalDirs = async () => {
    try {
      const res = await call<any>("v1.fs.list_dirs", {});
      if (!disposed && Array.isArray(res?.dirs)) localDirs.set(res.dirs);
    } catch {}
  };

  const loadSlashCommands = async (refreshFlag = false) => {
    try {
      const targetMachine =
        selectedMachineId() && selectedMachineId() !== localMachineId()
          ? selectedMachineId()
          : undefined;
      const res = await agent.listCommands({
        conversationId: conversationId(),
        machineId: targetMachine,
        profileId: selectedProfileId() || undefined,
        projectId: selectedProjectId() || undefined,
        cwd: selectedCwd() || undefined,
        botTag: selectedBotTag() || undefined,
        scope: currentScope(),
        refresh: refreshFlag,
      });
      if (disposed) return;
      if (Array.isArray(res?.items) && !sameJson(slashCommands(), res.items)) {
        slashCommands.set(res.items);
      }
      setIfChanged(untrustedWorkspaceSkills, Boolean(res?.untrustedWorkspaceSkills));
    } catch {}
  };

  const refresh = async () => {
    await hydrateDrafts();
    if (disposed) return;
    try {
      const state = await agent.getActive();
      applyAgentState(state);
      if (!disposed && !draftTouchedSinceInit && draft().length === 0) {
        const saved = draftsByConv[conversationId()];
        if (typeof saved === "string" && saved.length > 0) {
          draft.set(saved);
        }
      }
    } catch {}
    try {
      const shellState = await call<any>("v1.state.get", {});
      if (!disposed && typeof shellState?.navigator_hidden === "boolean") {
        setIfChanged(navigatorHidden, shellState.navigator_hidden);
      }
    } catch {}
    try {
      const list = await call<ProjectItem[]>("v1.projects.list", {});
      if (!disposed && Array.isArray(list)) projects.set(list);
    } catch {}
    try {
      const list = await call<BotItem[]>("v1.bots.list", {});
      if (!disposed && Array.isArray(list)) bots.set(list);
    } catch {}
    try {
      const conn = await call<any>("v1.connection.get", {});
      if (!disposed) setIfChanged(workerUpdateAvailable, Boolean(conn?.worker_update_available));
    } catch {}
    try {
      const tasks = await call<any>("v1.task.checkpoint.list", {});
      if (!disposed && Array.isArray(tasks?.items) && !sameJson(taskCheckpoints(), tasks.items)) {
        taskCheckpoints.set(tasks.items);
      }
    } catch {}
    await Promise.all([
      loadMachines(),
      loadProfiles(selectedMachineId()),
      loadLocalDirs(),
      loadModelFamilies(),
      loadSlashCommands(),
    ]);
  };

  const offAgent = agent.onChange((st) => {
    if (disposed) return;
    const prevKey = `${selectedMachineId() || ""}|${selectedProfileId() || ""}|${selectedProjectId() || ""}|${selectedCwd() || ""}|${selectedBotTag() || ""}|${sessionAvailableCommands().length}`;
    applyAgentState(st);
    const nextKey = `${selectedMachineId() || ""}|${selectedProfileId() || ""}|${selectedProjectId() || ""}|${selectedCwd() || ""}|${selectedBotTag() || ""}|${sessionAvailableCommands().length}`;
    if (prevKey !== nextKey) {
      void loadModelFamilies();
      void loadSlashCommands();
    }
  });
  const offProfiles = agent.onProfilesChange((items) => {
    if (disposed) return;
    agentProfiles.set(items);
    void loadModelFamilies();
    void loadSlashCommands();
  });
  onHostEvent("v1.model_families.changed", () => {
    if (!disposed) void loadModelFamilies();
  });
  onHostEvent("v1.commands.changed", () => {
    if (!disposed) void loadSlashCommands();
  });
  onHostEvent("v1.skills.changed", () => {
    if (!disposed) void loadSlashCommands();
  });
  const offMode = workspace.onModeChange(() => {
    if (!disposed) void loadSlashCommands();
  });
  onHostEvent("v1.connection.changed", (conn: any) => {
    if (disposed) return;
    if (conn && typeof conn.worker_update_available === "boolean") {
      setIfChanged(workerUpdateAvailable, conn.worker_update_available);
    }
    void loadMachines();
  });
  onHostEvent("v1.projects.changed", (list: any) => {
    if (!disposed && Array.isArray(list)) projects.set(list);
  });
  onHostEvent("v1.bots.changed", (list: any) => {
    if (!disposed && Array.isArray(list)) bots.set(list);
  });
  onHostEvent("v1.tasks.changed", (payload: any) => {
    if (
      !disposed &&
      Array.isArray(payload?.items) &&
      !sameJson(taskCheckpoints(), payload.items)
    ) {
      taskCheckpoints.set(payload.items);
    }
  });
  onHostEvent("v1.state.changed", (s: any) => {
    if (!disposed && typeof s?.navigator_hidden === "boolean") {
      setIfChanged(navigatorHidden, s.navigator_hidden);
    }
  });

  onCleanup(() => {
    disposed = true;
    offMode();
    threadScroll = null;
    offAgent();
    offProfiles();
    stopTurnTimer();
    if (pasteNoticeTimer !== null) {
      clearTimeout(pasteNoticeTimer);
      pasteNoticeTimer = null;
    }
    if (scrollRafId !== null) {
      try {
        cancelAnimationFrame(scrollRafId);
      } catch {}
      scrollRafId = null;
    }
    flushStoredDrafts();
  });

  const PERMISSION_TIERS = ["plan", "ask", "accept_edits", "auto"] as const;

  const normalizePermissionTier = (raw: string | null | undefined): string => {
    const v = (raw || "").trim().toLowerCase();
    if (v === "plan" || v === "ask" || v === "accept_edits" || v === "auto") return v;
    if (v === "manual") return "ask";
    return "ask";
  };

  const setPermissionMode = async (nextMode: string) => {
    const normalized = normalizePermissionTier(nextMode);
    permissionMode.set(normalized);
    await agent
      .update({
        conversationId: conversationId(),
        permissionMode: normalized,
      })
      .catch(() => {});
  };

  const togglePermissionMode = async () => {
    const cur = normalizePermissionTier(permissionMode());
    const idx = PERMISSION_TIERS.indexOf(cur as (typeof PERMISSION_TIERS)[number]);
    const nextMode = PERMISSION_TIERS[(idx + 1) % PERMISSION_TIERS.length];
    await setPermissionMode(nextMode);
  };

  const selectMachine = async (val: string | null) => {
    const next = val || null;
    setIfChanged(selectedMachineId, next);
    sessionAvailableModels.set([]);
    sessionAvailableEfforts.set([]);
    await agent
      .update({
        conversationId: conversationId(),
        machineId: next,
      })
      .catch(() => {});
    await loadProfiles(next);
    await loadModelFamilies();
    await loadSlashCommands();
  };

  const selectProfile = async (val: string | null) => {
    const next = val || null;
    setIfChanged(selectedProfileId, next);
    sessionAvailableModels.set([]);
    sessionAvailableEfforts.set([]);
    sessionAvailableCommands.set([]);
    const catalog = resolveProfileModels(agentProfiles(), next);
    const curPin = pinnedModel();
    const shouldClearPin =
      Boolean(curPin) && catalog.length > 0 && !catalog.some((m) => m.model_id === curPin);
    if (shouldClearPin) setIfChanged(pinnedModel, null);
    const res = await agent
      .update({
        conversationId: conversationId(),
        profileId: next,
        ...(shouldClearPin ? { pinnedModel: null } : {}),
      })
      .catch(() => null);
    if (res?.conversation) applyAgentState(res);
    await loadModelFamilies();
    await loadSlashCommands();
  };

  const selectBot = async (val: string | null) => {
    const next = val ? val.trim().replace(/^@/, "") || null : null;
    if (isMainEweSession() && next?.toLowerCase() !== "ewe") {
      showPasteNotice(
        "@ewe 主会话角色不可覆盖；请直接向 @ewe 说明用独狼模式或输入 @lonewolf <任务> 以派发新 Thread",
      );
      return;
    }
    setIfChanged(selectedBotTag, next);
    await agent
      .update({
        conversationId: conversationId(),
        botTag: next,
      })
      .catch(() => {});
    await loadSlashCommands();
  };

  const selectFolder = async (val: string | null) => {
    if (!val) {
      setIfChanged(selectedProjectId, null);
      setIfChanged(selectedCwd, null);
      await agent
        .update({
          conversationId: conversationId(),
          projectId: null,
          cwd: null,
        })
        .catch(() => {});
      await loadModelFamilies();
      await loadSlashCommands();
      return;
    }
    if (val.startsWith("project:")) {
      const pid = val.slice("project:".length);
      const proj = projects().find((p) => p.id === pid);
      setIfChanged(selectedProjectId, pid);
      setIfChanged(selectedCwd, proj?.workspace_path || null);
      await agent
        .update({
          conversationId: conversationId(),
          projectId: pid,
          cwd: proj?.workspace_path || null,
        })
        .catch(() => {});
      await loadModelFamilies();
      await loadSlashCommands();
    } else if (val.startsWith("dir:")) {
      const dirPath = val.slice("dir:".length);
      setIfChanged(selectedProjectId, null);
      setIfChanged(selectedCwd, dirPath);
      await agent
        .update({
          conversationId: conversationId(),
          projectId: null,
          cwd: dirPath,
        })
        .catch(() => {});
      await loadModelFamilies();
      await loadSlashCommands();
    }
  };

  const selectModelFamily = async (familyId: string) => {
    const normalized = familyId.trim().toLowerCase();
    setIfChanged(selectedModelFamily, normalized);
    setIfChanged(pinnedModel, null);
    setIfChanged(effortOverride, null);
    const res = await agent
      .update({
        conversationId: conversationId(),
        modelFamily: normalized,
        pinnedModel: null,
        effortOverride: null,
      })
      .catch(() => null);
    if (res?.conversation) applyAgentState(res);
    await loadModelFamilies();
  };

  const selectPinnedModel = async (modelId: string | null) => {
    const next = modelId ? modelId.trim() || null : null;
    setIfChanged(pinnedModel, next);
    if (next) {
      setIfChanged(selectedModelFamily, null);
    }
    const res = await agent
      .update({
        conversationId: conversationId(),
        pinnedModel: next,
        ...(next ? { modelFamily: null } : {}),
      })
      .catch(() => null);
    if (res?.conversation) applyAgentState(res);
    await loadModelFamilies();
  };

  const selectEffortOverride = async (effortVal: string | null) => {
    const next = effortVal ? effortVal.trim() || null : null;
    setIfChanged(effortOverride, next);
    const res = await agent
      .update({
        conversationId: conversationId(),
        effortOverride: next,
      })
      .catch(() => null);
    if (res?.conversation) applyAgentState(res);
  };

  const openModelFamiliesSettings = () => {
    void call("v1.command.run", {
      name: "frame.open",
      args: { screen: "settings", tab: "model-families" },
    }).catch(() => {});
  };

  const selectModelOrEffort = async (val: string | null) => {
    if (!val) return;
    if (val.startsWith("family:")) {
      await selectModelFamily(val.slice("family:".length));
    } else if (val.startsWith("model:")) {
      const next = val.slice("model:".length) || null;
      await selectPinnedModel(next);
    } else if (val.startsWith("effort:")) {
      const next = val.slice("effort:".length) || null;
      await selectEffortOverride(next);
    }
  };

  const activateSkill = (skill: InvokedSkill) => {
    const cleanName = skill.name.trim().replace(/^\//, "");
    if (!cleanName) return;
    activeSkills.update((prev) => {
      if (prev.some((s) => s.name.toLowerCase() === cleanName.toLowerCase())) {
        return prev;
      }
      return [...prev, { ...skill, name: cleanName }];
    });
  };

  const removeSkill = (name: string) => {
    const target = name.trim().toLowerCase();
    activeSkills.update((prev) => prev.filter((s) => s.name.toLowerCase() !== target));
  };

  const clearActiveCommand = () => {
    activeCommand.set(null);
  };

  const executeBuiltinCommand = async (name: string, rawArg?: string): Promise<boolean> => {
    const cmd = name.trim().toLowerCase();
    const arg = (rawArg ?? "").trim();
    switch (cmd) {
      case "clear":
        await agent.setActive({ conversationId: null, scope: currentScope() });
        return true;
      case "mode":
        if (arg) {
          await setPermissionMode(arg);
        } else {
          await togglePermissionMode();
        }
        return true;
      case "plan":
        await setPermissionMode("plan");
        return true;
      case "diff":
        await workspace
          .openPanel({ slot: sideSlotId, panelId: "toolbox", payload: { tab: "changes" } })
          .catch(() => {});
        return true;
      case "context":
        await workspace.setDetails(true).catch(() => {});
        return true;
      case "settings":
        await call("v1.command.run", { name: "frame.open", args: { screen: "settings" } }).catch(
          () => {},
        );
        return true;
      case "model": {
        if (!arg) return false;
        const lower = arg.toLowerCase();
        if (lower.startsWith("family:")) {
          await selectModelFamily(arg.slice("family:".length));
          return true;
        }
        if (lower.startsWith("model:")) {
          await selectPinnedModel(arg.slice("model:".length) || null);
          return true;
        }
        const fam = visibleModelFamilies().find(
          (f) => f.familyId.toLowerCase() === lower || f.name.toLowerCase() === lower,
        );
        if (fam) {
          await selectModelFamily(fam.familyId);
          return true;
        }
        const mod = availableModels().find(
          (m) => m.model_id.toLowerCase() === lower || m.name.toLowerCase() === lower,
        );
        await selectPinnedModel(mod ? mod.model_id : arg);
        return true;
      }
      case "effort": {
        if (!arg) return false;
        const lower = arg.toLowerCase();
        if (lower === "default" || lower === "auto" || lower === "none" || lower === "clear") {
          await selectEffortOverride(null);
          return true;
        }
        const eff = availableEfforts().find(
          (e) => e.value.toLowerCase() === lower || e.name.toLowerCase() === lower,
        );
        await selectEffortOverride(eff ? eff.value : arg);
        return true;
      }
      case "bot": {
        if (!arg) return false;
        const clean = arg.replace(/^@/, "").toLowerCase();
        if (isMainEweSession() && clean !== "ewe") {
          showPasteNotice(
            "@ewe 主会话角色不可覆盖；请直接向 @ewe 说明用独狼模式或输入 @lonewolf <任务> 以派发新 Thread",
          );
          return true;
        }
        if (clean === "none" || clean === "clear" || clean === "off") {
          await selectBot(null);
          return true;
        }
        const matched = bots().find(
          (b) => b.tag.toLowerCase() === clean || b.name.toLowerCase() === clean,
        );
        await selectBot(matched ? matched.tag : clean);
        return true;
      }
      default:
        return false;
    }
  };

  const applySlashCommandSelection = async (item: SlashCommandItem, prefixBeforeSlash: string) => {
    if (item.kind === "skill") {
      activateSkill({
        name: item.name,
        source: item.source,
        path: item.skillPath ?? null,
      });
      setDraftText(prefixBeforeSlash, true);
      return;
    }
    if (item.kind === "builtin") {
      if (!item.acceptsArgs) {
        setDraftText("", true);
        await executeBuiltinCommand(item.name);
      } else {
        setDraftText(`${prefixBeforeSlash}/${item.name} `, true);
      }
      return;
    }
    // prompt_command 或 agent_native
    if (!item.acceptsArgs) {
      setDraftText("", true);
      const cmdObj: InvokedCommand = { name: item.name, kind: item.kind };
      if (isRunning()) {
        await steerWithText("", [], undefined, [], cmdObj);
      } else {
        await dispatchText("", "send", [], undefined, [], cmdObj);
      }
      return;
    }
    activeCommand.set({ name: item.name, kind: item.kind });
    setDraftText(prefixBeforeSlash, true);
  };

  const dispatchText = async (
    rawText: string,
    mode: "send" | "steer" = "send",
    explicitAttachments?: PendingAttachment[],
    onFailureRestore?: () => void,
    explicitSkills?: InvokedSkill[],
    explicitCommand?: InvokedCommand | null,
  ) => {
    const raw = rawText.trim();
    const fromDraft = !explicitAttachments && !explicitSkills && explicitCommand === undefined;
    const atts = explicitAttachments ?? pendingAttachments();
    let skills: InvokedSkill[] = [...(explicitSkills ?? activeSkills())];
    let invokedCmd: InvokedCommand | null =
      explicitCommand !== undefined ? explicitCommand : activeCommand();

    if (!raw && atts.length === 0 && skills.length === 0 && !invokedCmd) return;

    // 常驻 @ewe 主会话不可被行首 @tag 覆盖角色；保留完整文本（如 `@lonewolf ...`）交给 @ewe 派发新 Thread
    const mainEwe = isMainEweSession();
    const tagMatch = mainEwe ? null : raw.match(/^@([a-zA-Z0-9_-]+)\s+/);
    const botTag = mainEwe ? "ewe" : tagMatch ? tagMatch[1] : selectedBotTag() || undefined;
    let text = tagMatch ? raw.slice(tagMatch[0].length).trim() : raw;

    // 兼容用户手打 `/cmd args`（未点击菜单）：自动按命令目录分流 Builtin / Skill / Prompt / Native
    if (!invokedCmd && text.startsWith("/")) {
      const m = text.match(/^\/([a-zA-Z0-9_.:-]+)(?:\s+([\s\S]*))?$/);
      if (m) {
        const cmdName = m[1];
        const cmdArgs = (m[2] ?? "").trim();
        const lower = cmdName.toLowerCase();
        const catalogHit = slashCommands().find((c) => c.name.toLowerCase() === lower);
        if (
          catalogHit?.kind === "builtin" ||
          ["clear", "mode", "settings", "model", "effort", "bot"].includes(lower)
        ) {
          const handled = await executeBuiltinCommand(lower, cmdArgs);
          if (handled) return;
        }
        if (catalogHit?.kind === "skill") {
          if (!skills.some((s) => s.name.toLowerCase() === lower)) {
            skills.push({
              name: catalogHit.name,
              source: catalogHit.source,
              path: catalogHit.skillPath ?? null,
            });
          }
          text = cmdArgs;
        } else if (catalogHit) {
          invokedCmd = {
            name: catalogHit.name,
            kind: catalogHit.kind,
            ...(cmdArgs ? { args: cmdArgs } : {}),
          };
          text = cmdArgs;
        }
      }
    } else if (invokedCmd && text && !invokedCmd.args) {
      invokedCmd = { ...invokedCmd, args: text };
    }

    if (!text.trim() && atts.length === 0 && skills.length === 0 && !invokedCmd) return;

    const targetConvId = conversationId();
    beginSending(targetConvId);
    syncWaitingFlag(messages(), turnState(), activeTurnId(), true);
    stickToBottom = true;
    const prevDraftSkills = fromDraft ? [...activeSkills()] : [];
    const prevDraftCmd = fromDraft ? activeCommand() : null;
    try {
      const attachments: AgentAttachmentInput[] | undefined =
        atts.length > 0
          ? atts.map((a) => ({ name: a.name, mimeType: a.mimeType, data: a.data }))
          : undefined;
      if (fromDraft) {
        if (atts.length > 0) pendingAttachments.set([]);
        if (prevDraftSkills.length > 0) activeSkills.set([]);
        if (prevDraftCmd) activeCommand.set(null);
      }
      const payload = {
        scope: currentScope(),
        conversationId: targetConvId,
        projectId: selectedProjectId() || undefined,
        machineId: selectedMachineId() || undefined,
        profileId: selectedProfileId() || undefined,
        cwd: selectedCwd() || undefined,
        botTag,
        model: pinnedModel() || undefined,
        modelFamily: !pinnedModel() ? selectedModelFamily() || undefined : undefined,
        effort: effortOverride() || undefined,
        text,
        attachments,
        ...(skills.length > 0 ? { skills } : {}),
        ...(invokedCmd ? { command: invokedCmd } : {}),
      };
      const res = mode === "steer" ? await agent.steer(payload) : await agent.send(payload);
      if (disposed) return;
      if (res?.conversation) {
        if (conversationId() === targetConvId) {
          applyAgentState(res);
          scrollToBottom(false);
        } else if (Array.isArray(res.sessions)) {
          sessionsList.set(res.sessions);
        }
      } else if (conversationId() === targetConvId) {
        scrollToBottom(false);
      }
    } catch {
      if (disposed) return;
      const stillOnSameConv = conversationId() === targetConvId;
      if (fromDraft) {
        if (!stillOnSameConv) {
          if (raw && !draftsByConv[targetConvId]) {
            draftsByConv[targetConvId] = raw;
            draftDirty = true;
            flushStoredDrafts();
          }
          if (atts.length > 0) {
            attachmentsByConv[targetConvId] = [
              ...atts,
              ...(attachmentsByConv[targetConvId] ?? []),
            ];
          }
          if (prevDraftSkills.length > 0) {
            skillsByConv[targetConvId] = prevDraftSkills;
          }
          if (prevDraftCmd) {
            commandByConv[targetConvId] = prevDraftCmd;
          }
          return;
        }
        if (raw && !draft()) {
          setDraftText(raw, true);
        }
        if (prevDraftSkills.length > 0 && activeSkills().length === 0) {
          activeSkills.set(prevDraftSkills);
        }
        if (prevDraftCmd && !activeCommand()) {
          activeCommand.set(prevDraftCmd);
        }
        if (atts.length > 0) {
          pendingAttachments.update((prev) => [...atts, ...prev]);
          showPasteNotice("发送失败，附件已保留，请重试");
        } else {
          showPasteNotice("发送失败，请重试");
        }
      } else if (onFailureRestore) {
        onFailureRestore();
        if (stillOnSameConv) {
          showPasteNotice("排队消息发送失败，已放回队列");
        }
      } else if (stillOnSameConv) {
        showPasteNotice("发送失败，请重试");
      }
    } finally {
      if (!disposed) {
        endSending(targetConvId);
        syncWaitingFlag(messages(), turnState(), activeTurnId());
      }
    }
  };

  const steerWithText = async (
    rawText: string,
    explicitAttachments?: PendingAttachment[],
    onFailureRestore?: () => void,
    explicitSkills?: InvokedSkill[],
    explicitCommand?: InvokedCommand | null,
  ) => {
    const text = rawText.trim();
    const atts = explicitAttachments ?? pendingAttachments();
    const skills = explicitSkills ?? activeSkills();
    const cmd = explicitCommand !== undefined ? explicitCommand : activeCommand();
    if (!text && atts.length === 0 && skills.length === 0 && !cmd) return;
    steering = true;
    try {
      await dispatchText(
        text,
        "steer",
        explicitAttachments,
        onFailureRestore,
        explicitSkills,
        explicitCommand,
      );
    } finally {
      steering = false;
    }
  };

  const drainNextQueued = (convId: string) => {
    const list = queuedByConv()[convId] ?? [];
    if (list.length === 0) return;
    const [head, ...rest] = list;
    queuedByConv.update((prev) => ({ ...prev, [convId]: rest }));
    void dispatchText(
      head.text,
      "send",
      head.attachments,
      () => {
        queuedByConv.update((prev) => ({
          ...prev,
          [convId]: [head, ...(prev[convId] ?? [])],
        }));
      },
      head.skills ?? [],
      head.command ?? null,
    );
  };

  const submitMessage = async () => {
    const raw = draft().trim();
    const atts = pendingAttachments();
    const skills = activeSkills();
    const cmd = activeCommand();
    if (!raw && atts.length === 0 && skills.length === 0 && !cmd) return;
    setDraftText("", true);
    if (isRunning()) {
      await steerWithText(raw);
    } else {
      await dispatchText(raw);
    }
  };

  const addPastedFiles = (files: PastedFileInput[]): PastedFilesResult => {
    const result: PastedFilesResult = {
      accepted: 0,
      rejectedOversize: [],
      rejectedTotalOversize: [],
      rejectedLimit: 0,
      rejectedEmpty: 0,
    };
    if (!files || files.length === 0) return result;
    const current = pendingAttachments();
    const accepted: PendingAttachment[] = [];
    let totalBytes = current.reduce((sum, item) => sum + item.size, 0);
    for (const file of files) {
      if (current.length + accepted.length >= MAX_PENDING_ATTACHMENTS) {
        result.rejectedLimit += 1;
        continue;
      }
      const data = file.data;
      if (!data) {
        result.rejectedEmpty += 1;
        continue;
      }
      const isImage = (file.mimeType || "").startsWith("image/");
      if (!isImage) continue;
      if (file.size > MAX_ATTACHMENT_BYTES) {
        result.rejectedOversize.push(file.name || "图片");
        continue;
      }
      if (totalBytes + file.size > MAX_TOTAL_ATTACHMENT_BYTES) {
        result.rejectedTotalOversize.push(file.name || "图片");
        continue;
      }
      attachmentSeq += 1;
      totalBytes += file.size;
      accepted.push({
        id: `att-${attachmentSeq}`,
        name: file.name || `pasted-image-${attachmentSeq}.png`,
        mimeType: file.mimeType || "image/png",
        data,
        size: file.size,
        isImage,
      });
    }
    result.accepted = accepted.length;
    if (accepted.length > 0) {
      pendingAttachments.set([...current, ...accepted]);
    }
    return result;
  };

  const removeAttachment = (id: string) => {
    pendingAttachments.update((prev) => prev.filter((a) => a.id !== id));
  };

  const clearAttachments = () => {
    pendingAttachments.set([]);
  };

  const sendDirectMessage = async (rawText: string) => {
    const raw = rawText.trim();
    if (!raw) return;
    if (isRunning()) {
      await steerWithText(raw, []);
    } else {
      await dispatchText(raw, "send", []);
    }
  };

  const queueMessage = async () => {
    const raw = draft().trim();
    const hasSkills = activeSkills().length > 0;
    const hasCmd = Boolean(activeCommand());
    if (!raw && pendingAttachments().length === 0 && !hasSkills && !hasCmd) return;
    setDraftText("", true);
    if (!isRunning()) {
      await dispatchText(raw);
      return;
    }
    const cid = conversationId();
    const queuedAtts = pendingAttachments();
    const queuedSkills = activeSkills();
    const queuedCmd = activeCommand();
    pendingAttachments.set([]);
    activeSkills.set([]);
    activeCommand.set(null);
    const item: QueuedMessage = {
      id: `q-${Date.now()}-${nextQueueSeq++}`,
      text: raw,
      attachments: queuedAtts,
      skills: queuedSkills,
      command: queuedCmd,
    };
    queuedByConv.update((prev) => ({
      ...prev,
      [cid]: [...(prev[cid] ?? []), item],
    }));
  };

  const removeQueued = (id: string) => {
    const cid = conversationId();
    queuedByConv.update((prev) => ({
      ...prev,
      [cid]: (prev[cid] ?? []).filter((item) => item.id !== id),
    }));
  };

  const sendQueuedNow = async (id: string) => {
    const cid = conversationId();
    const list = queuedByConv()[cid] ?? [];
    const target = list.find((item) => item.id === id);
    if (!target) return;
    queuedByConv.update((prev) => ({
      ...prev,
      [cid]: (prev[cid] ?? []).filter((item) => item.id !== id),
    }));
    await steerWithText(
      target.text,
      target.attachments,
      () => {
        queuedByConv.update((prev) => ({
          ...prev,
          [cid]: [target, ...(prev[cid] ?? [])],
        }));
      },
      target.skills ?? [],
      target.command ?? null,
    );
  };

  const approve = async (requestId: string, allow: boolean) => {
    await agent.approve({
      conversationId: conversationId(),
      requestId,
      allow,
    });
    await refresh();
  };

  const subagentRunById = (runId: string): SubagentRunSummary | undefined =>
    subagentRuns().find((r) => r.id === runId);

  const openSubagentPane = async (runId?: string) => {
    await workspace.openPanel({
      slot: sideSlotId,
      panelId: "subagent-pane",
      ...(runId ? { payload: { runId } } : {}),
    });
  };

  const approveSubagent = async (runId: string, requestId: string, allow: boolean) => {
    await agent.approveSubagent({
      conversationId: conversationId(),
      runId,
      requestId,
      allow,
    });
    await refresh();
  };

  const sessionById = (id: string): Conversation | undefined =>
    sessionsList().find((s) => s.id === id);

  const openConversation = async (id: string) => {
    if (!id) return;
    await agent.setActive({ conversationId: id });
  };

  const cancelTurn = async () => {
    cancelNotice.set(null);
    const res = await agent.cancel({ conversationId: conversationId() });
    if (!disposed && res && res.ok === false && res.message) {
      cancelNotice.set(res.message);
    }
    await refresh();
  };

  const rotateHandoff = async () => {
    if (handoffBusy()) return;
    handoffBusy.set(true);
    handoffError.set(null);
    try {
      await agent.handoffRotate({ conversationId: conversationId() });
      await refresh();
    } catch (err: any) {
      if (!disposed) {
        handoffError.set(String(err?.message || err || "触发交接失败"));
      }
    } finally {
      if (!disposed) handoffBusy.set(false);
    }
  };

  const resumeHandoff = async () => {
    if (handoffBusy()) return;
    handoffBusy.set(true);
    handoffError.set(null);
    try {
      await agent.handoffResume({ conversationId: conversationId() });
      await refresh();
    } catch (err: any) {
      if (!disposed) {
        handoffError.set(String(err?.message || err || "恢复执行失败"));
      }
    } finally {
      if (!disposed) handoffBusy.set(false);
    }
  };

  const saveProjectInstructions = async (id: string, instructions: string) => {
    // Upsert replaces the entire project, including bindings and knowledge references.
    const project = await call<ProjectItem>("v1.projects.get", { id });
    const saved = await call<ProjectItem>("v1.projects.upsert", { ...project, instructions });
    if (!disposed) projects.update((list) => list.map((p) => (p.id === id ? saved : p)));
  };

  const updateWorker = async () => {
    if (workerUpdating()) return;
    workerUpdating.set(true);
    workerUpdateError.set(null);
    try {
      await call("v1.connection.worker.update", {});
      if (!disposed) setIfChanged(workerUpdateAvailable, false);
    } catch (err: any) {
      if (!disposed) workerUpdateError.set(String(err?.message || err || "Worker update failed"));
    } finally {
      if (!disposed) workerUpdating.set(false);
    }
  };

  const resumeTaskCheckpoint = async (taskId: string) => {
    if (resumingTaskId() || isRunning()) return;
    resumingTaskId.set(taskId);
    try {
      const res = await call<any>("v1.task.checkpoint.audit", { taskId });
      if (disposed) return;
      const prompt = typeof res?.resumePrompt === "string" ? res.resumePrompt.trim() : "";
      if (!prompt || res?.audit?.suggestedState === "waiting_upgrade") {
        await refresh();
        return;
      }
      await call("v1.task.checkpoint.dismiss", { taskId });
      if (disposed) return;
      taskCheckpoints.update((list) => list.filter((it) => it.checkpoint.taskId !== taskId));
      await dispatchText(prompt, "send", []);
    } finally {
      if (!disposed) resumingTaskId.set(null);
    }
  };

  const dismissTaskCheckpoint = async (taskId: string) => {
    await call("v1.task.checkpoint.dismiss", { taskId }).catch(() => {});
    if (!disposed) {
      taskCheckpoints.update((list) => list.filter((it) => it.checkpoint.taskId !== taskId));
    }
  };

  // Seed synchronously from shared agent store so first frame already has messages/session.
  applyAgentState(agent.state());

  return {
    navigatorHidden,
    conversationId,
    title,
    branch,
    permissionMode,
    useWorktree,
    setPermissionMode,
    turnState,
    activeTurnId,
    turnElapsedMs,
    contextTokens,
    inputTokens,
    outputTokens,
    cacheReadTokens,
    cacheWriteTokens,
    contextWindow,
    subagentRuns,
    subagentRunById,
    openSubagentPane,
    approveSubagent,
    sessionById,
    openConversation,
    cancelNotice,
    diffAdded,
    diffRemoved,
    availableModels,
    availableEfforts,
    sessionAvailableCommands,
    slashCommands,
    untrustedWorkspaceSkills,
    activeSkills,
    activeCommand,
    activateSkill,
    removeSkill,
    clearActiveCommand,
    executeBuiltinCommand,
    applySlashCommandSelection,
    loadSlashCommands,
    modelFamilies,
    visibleModelFamilies,
    effectiveFamilyId,
    selectedModelFamily,
    pinnedModel,
    effortOverride,
    lastModelProvenance,
    messages,
    messageCount,
    pendingPermissions,
    hasMessages,
    showWaitingIndicator,
    workerUpdateAvailable,
    workerUpdating,
    workerUpdateError,
    updateWorker,
    taskCheckpoints,
    activeTaskCheckpoints,
    resumingTaskId,
    resumeTaskCheckpoint,
    dismissTaskCheckpoint,
    projects,
    bots,
    machines,
    agentProfiles,
    localDirs,
    selectedMachineId,
    selectedProfileId,
    selectedCwd,
    selectedProjectId,
    selectedBotTag,
    selectedModel,
    selectedEffort,
    draft,
    setDraftText,
    threadType,
    isMainEweSession,
    sending,
    isRunning,
    queuedMessages,
    pasteNotice,
    showPasteNotice,
    clearPasteNotice,
    attachThreadScroll,
    handleThreadScroll,
    refresh,
    togglePermissionMode,
    selectMachine,
    selectProfile,
    selectBot,
    selectFolder,
    selectModelFamily,
    selectPinnedModel,
    selectEffortOverride,
    openModelFamiliesSettings,
    selectModelOrEffort,
    submitMessage,
    sendDirectMessage,
    queueMessage,
    removeQueued,
    sendQueuedNow,
    approve,
    cancelTurn,
    executionMode,
    loneWolfPolicy,
    loneWolfState,
    handoffBusy,
    handoffError,
    rotateHandoff,
    resumeHandoff,
    saveProjectInstructions,
    pendingAttachments,
    addPastedFiles,
    removeAttachment,
    clearAttachments,
  };
}

export type ConversationStore = ReturnType<typeof createConversationStore>;

export type PastedFileInput = {
  name: string;
  mimeType: string;
  size: number;
  data: string;
};

export type PastedJsFile = {
  name?: string;
  type?: string;
  size?: number;
  arrayBuffer?: () => ArrayBuffer | Promise<ArrayBuffer>;
};

export type PastedFilesResult = {
  accepted: number;
  rejectedOversize: string[];
  rejectedTotalOversize: string[];
  rejectedLimit: number;
  rejectedEmpty: number;
};
