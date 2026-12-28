import { signal } from "nsh";
import {
  agent,
  call,
  filterSessionsByScope,
  onCleanup,
  onHostEvent,
  usePanelProps,
  useStorage,
  workspace,
  type AgentState,
  type Conversation,
} from "ewe";
import { View } from "ewe/ui";
import { ChatSidebar, type ProjectItem } from "./chat-sidebar";
import { CodeSidebar } from "./code-sidebar";
import { EweSidebar } from "./ewe-sidebar";

interface ConnectionInfo {
  mode?: string;
  connection_mode?: string | null;
  endpoint?: string;
}

function countPendingApprovals(sessions: Conversation[]): number {
  let total = 0;
  for (const s of sessions) {
    total += s.pending_permissions?.length ?? 0;
    for (const run of s.subagent_runs ?? []) {
      total += run.pending_permissions?.length ?? 0;
    }
  }
  return total;
}

function isThreadRunning(conv: Conversation): boolean {
  const activeSub = (conv.subagent_runs ?? []).some(
    (r) => r.state === "running" || r.state === "waiting_permission",
  );
  return (
    conv.turn_state === "running" ||
    conv.turn_state === "waiting_permission" ||
    activeSub
  );
}

export default function Navigator() {
  const storage = useStorage();
  const params = usePanelProps<{ primaryStackId?: string; sideSlotId?: string }>();
  const primaryStackId = () =>
    typeof params.primaryStackId === "string" ? params.primaryStackId : "workspace-primary";
  const sideSlotId = () =>
    typeof params.sideSlotId === "string" ? params.sideSlotId : "workspace-side";

  const sessions = signal<Conversation[]>(agent.sessions());
  const activeConversationId = signal<string>(agent.activeConversationId());
  const activeSurface = signal<string>("pane-chat");
  const projects = signal<ProjectItem[]>([]);
  const connection = signal<ConnectionInfo>({});
  const pinnedIds = signal<string[]>([]);
  let disposed = false;

  const run = (name: string, args: Record<string, unknown> = {}) =>
    call("v1.command.run", { name, args }).catch(() => {});

  const selectSurface = (blockId: string) => {
    activeSurface.set(blockId);
    void run("stack.select", { stackId: primaryStackId(), blockId });
  };

  const applyAgentState = (payload: AgentState) => {
    if (disposed || !payload) return;
    if (typeof payload.activeConversationId === "string") {
      activeConversationId.set(payload.activeConversationId);
    }
    if (Array.isArray(payload.sessions)) {
      sessions.set(payload.sessions);
    }
  };

  const applyShellState = (st: any) => {
    if (disposed) return;
    const surface = st?.active_stacks?.[primaryStackId()];
    if (typeof surface === "string" && surface) {
      activeSurface.set(surface);
    }
  };

  const refresh = async () => {
    try {
      const savedPins = await storage.get("pinned_chat_ids");
      if (!disposed && Array.isArray(savedPins)) {
        pinnedIds.set(savedPins.filter((x): x is string => typeof x === "string"));
      }
    } catch {}
    try {
      const state = await agent.getActive();
      applyAgentState(state);
    } catch {}
    try {
      const st = await call<any>("v1.state.get", {});
      applyShellState(st);
    } catch {}
    try {
      const list = await call<ProjectItem[]>("v1.projects.list", {});
      if (!disposed && Array.isArray(list)) projects.set(list);
    } catch {}
    try {
      const conn = await call<ConnectionInfo>("v1.connection.get", {});
      if (!disposed && conn) connection.set(conn);
    } catch {}
  };

  const offAgent = agent.onChange(applyAgentState);
  onHostEvent("v1.state.changed", applyShellState);
  onHostEvent("v1.projects.changed", (list: any) => {
    if (!disposed && Array.isArray(list)) projects.set(list);
  });
  onHostEvent("v1.connection.changed", (conn: any) => {
    if (!disposed && conn) connection.set(conn);
  });
  onCleanup(() => {
    disposed = true;
    offAgent();
  });

  const mode = () => workspace.mode();
  const returnMode = (): "chat" | "code" =>
    workspace.chrome()?.previousMode === "code" ? "code" : "chat";
  const chatSessions = () => filterSessionsByScope(sessions(), "chat");
  const codeSessions = () => filterSessionsByScope(sessions(), "code");
  const eweSessions = () => filterSessionsByScope(sessions(), "ewe");
  const pendingInboxCount = () => countPendingApprovals(sessions());
  const totalRunningCount = () => codeSessions().filter(isThreadRunning).length;

  const connLabel = () => {
    const c = connection();
    if (c.connection_mode === "cloud") return "cloud";
    if (c.mode && c.mode !== "local_only") return "worker";
    return "local";
  };

  const togglePin = (id: string) => {
    const cur = pinnedIds();
    const next = cur.includes(id) ? cur.filter((x) => x !== id) : [id, ...cur];
    pinnedIds.set(next);
    void storage.set("pinned_chat_ids", next).catch(() => {});
  };

  const startNewSession = async (scope: "chat" | "code", projectId?: string | null) => {
    selectSurface("pane-chat");
    const st = await agent.setActive({
      conversationId: null,
      projectId: projectId ?? null,
      scope,
      threadType: projectId ? "project" : "chat",
    });
    applyAgentState(st);
  };

  const openSession = async (id: string) => {
    selectSurface("pane-chat");
    const st = await agent.setActive({ conversationId: id });
    applyAgentState(st);
  };

  const openSessionDiff = async (id: string) => {
    await openSession(id);
    await workspace.openPanel({
      slot: sideSlotId(),
      panelId: "toolbox",
      payload: { tab: "changes" },
    });
  };

  const openSessionSubagents = async (id: string) => {
    await openSession(id);
    await workspace.openPanel({ slot: sideSlotId(), panelId: "subagent-pane" });
  };

  const handoffToCode = async (conv: Conversation) => {
    try {
      await call("v1.agent.handoff", {
        sourceConversationId: conv.id,
        projectId: conv.project_id ?? null,
      });
    } catch {
      // Fallback before Phase 4 RPC: switch to code & open a linked thread
      await workspace.setMode("code").catch(() => {});
      await startNewSession("code", conv.project_id ?? null);
    }
    await workspace.setMode("code").catch(() => {});
    selectSurface("pane-chat");
  };

  const createProject = async (name: string, workspacePath: string) => {
    const id = `proj-${Date.now()}`;
    await call("v1.projects.upsert", {
      id,
      name,
      workspace_path: workspacePath || null,
      description: "",
      instructions: "",
    });
    await refresh();
  };

  const openMainEweSession = async () => {
    selectSurface("pane-chat");
    const existing = eweSessions().find(
      (s) => s.thread_type === "ewe" || s.active_bot_tag?.toLowerCase() === "ewe",
    );
    const st = await agent.setActive({
      conversationId: existing?.id ?? null,
      scope: "ewe",
      threadType: "ewe",
      botTag: "ewe",
    });
    applyAgentState(st);
  };

  const openMemoryPanel = async () => {
    selectSurface("pane-chat");
    await workspace.openPanel({ slot: sideSlotId(), panelId: "memory" });
  };

  const exitStudioToRegularMode = () => {
    void workspace.setMode(returnMode()).catch(() => {});
    selectSurface("pane-chat");
  };

  const stopAllActive = async (targetScope: "code" | "ewe" = "code") => {
    const list = targetScope === "ewe" ? eweSessions() : codeSessions();
    for (const s of list) {
      if (s.turn_state === "running" || s.turn_state === "waiting_permission") {
        await agent.cancel({ conversationId: s.id }).catch(() => {});
      }
    }
  };

  void refresh();

  return (
    <View testID="navigator" class="flex-1 flex-col min-w-0 min-h-0">
      <If
        when={mode() === "ewe"}
        else={
          <If
            when={mode() === "code"}
            else={
              <ChatSidebar
                sessions={chatSessions}
                activeConversationId={activeConversationId}
                activeSurface={activeSurface}
                projects={projects}
                pinnedIds={pinnedIds}
                onTogglePin={togglePin}
                onNewChat={(pid) => void startNewSession("chat", pid)}
                onOpenSession={(id) => void openSession(id)}
                onOpenSearch={() => void run("frame.open", { screen: "search" })}
                onOpenLibrary={() => selectSurface("pane-library")}
                onRenameSession={(id, title) =>
                  void agent.update({ conversationId: id, title }).catch(() => {})
                }
                onHandoffToCode={(conv) => void handoffToCode(conv)}
                onDeleteSession={(id) => void agent.delete(id).catch(() => {})}
                onCreateProject={createProject}
              />
            }
          >
            <CodeSidebar
              sessions={codeSessions}
              activeConversationId={activeConversationId}
              activeSurface={activeSurface}
              projects={projects}
              pendingInboxCount={pendingInboxCount}
              totalRunningCount={totalRunningCount}
              connLabel={connLabel}
              onNewSession={(pid) => void startNewSession("code", pid)}
              onOpenSession={(id) => void openSession(id)}
              onOpenSessionDiff={(id) => void openSessionDiff(id)}
              onOpenSessionSubagents={(id) => void openSessionSubagents(id)}
              onOpenSearch={() => void run("frame.open", { screen: "search" })}
              onSelectSurface={selectSurface}
              onToggleConcluded={(conv) =>
                void agent
                  .update({ conversationId: conv.id, concluded: !conv.concluded })
                  .catch(() => {})
              }
              onRenameSession={(id, title) =>
                void agent.update({ conversationId: id, title }).catch(() => {})
              }
              onDeleteSession={(id) => void agent.delete(id).catch(() => {})}
              onStopAllActive={() => void stopAllActive("code")}
            />
          </If>
        }
      >
        <EweSidebar
          sessions={eweSessions}
          activeConversationId={activeConversationId}
          activeSurface={activeSurface}
          returnMode={returnMode}
          connLabel={connLabel}
          onExitStudio={exitStudioToRegularMode}
          onOpenMainEwe={() => void openMainEweSession()}
          onOpenSession={(id) => void openSession(id)}
          onOpenSessionSubagents={(id) => void openSessionSubagents(id)}
          onOpenMemoryPanel={() => void openMemoryPanel()}
          onOpenSystem={() => selectSurface("pane-system")}
          onToggleConcluded={(conv) =>
            void agent
              .update({ conversationId: conv.id, concluded: !conv.concluded })
              .catch(() => {})
          }
          onStopAllActive={() => void stopAllActive("ewe")}
        />
      </If>
    </View>
  );
}
