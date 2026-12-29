import { effect, Scroll, signal, Text, View } from "nsh";
import { Button, Input, Link } from "nsh/base";
import { agent, call, theme, usePanelProps, useWorkspacePanel, workspace } from "ewe";
import { Icon, type IconName } from "ewe/ui";

type ToolboxTab = "changes" | "terminal" | "preview" | "artifacts";

interface GitFileChange {
  path: string;
  status: string;
  added: number;
  removed: number;
  untracked: boolean;
}

interface GitStatusPayload {
  isRepo: boolean;
  branch?: string | null;
  isWorktree: boolean;
  repoRoot?: string | null;
  files: GitFileChange[];
  totalAdded: number;
  totalRemoved: number;
  remoteDegraded: boolean;
  reason?: string | null;
}

interface TerminalLine {
  id: string;
  kind: "cmd" | "out" | "err";
  text: string;
}

interface ArtifactSummary {
  id: string;
  title: string;
  kind: string;
  version: number;
  updatedAt?: number;
}

interface ArtifactFull extends ArtifactSummary {
  content: string;
}

export default function Toolbox() {
  const colors = theme();
  const panelProps = usePanelProps<{ embedded?: boolean; mode?: string }>();
  const wsPanel = useWorkspacePanel("workspace-side", "toolbox");

  const defaultTab = (): ToolboxTab => {
    if (panelProps.mode === "artifacts" || workspace.mode() === "chat") return "artifacts";
    return "changes";
  };

  const activeTab = signal<ToolboxTab>(defaultTab());

  // ── Changes / Diff state ──
  const gitStatus = signal<GitStatusPayload | null>(null);
  const gitLoading = signal(false);
  const selectedFile = signal<string | null>(null);
  const diffText = signal<string>("");
  const diffLoading = signal(false);
  const commentLine = signal<{ file: string; lineIdx: number; lineText: string } | null>(null);
  const commentDraft = signal("");
  const gitNotice = signal<string | null>(null);

  // ── Terminal PTY state ──
  const termId = signal<string | null>(null);
  const termCmd = signal("");
  const termBusy = signal(false);
  const termLines = signal<TerminalLine[]>([]);

  // ── Preview / Browser state ──
  const previewUrl = signal("http://127.0.0.1:3000");
  const previewInput = signal("http://127.0.0.1:3000");
  const previewKey = signal(0);

  // ── Artifacts state (Chat mode) ──
  const artifacts = signal<ArtifactSummary[]>([]);
  const activeArtifact = signal<ArtifactFull | null>(null);

  const conv = () => agent.conversation();
  const cwd = () => conv()?.cwd || "";
  const machineId = () => conv()?.machine_id || undefined;

  // React to workspace-side dynamic payload (e.g. clicking `+add -del` opens `changes`)
  effect(() => {
    const payload = wsPanel().payload;
    if (payload && typeof payload.tab === "string") {
      if (
        payload.tab === "changes" ||
        payload.tab === "terminal" ||
        payload.tab === "preview" ||
        payload.tab === "artifacts"
      ) {
        activeTab.set(payload.tab);
      }
    }
  });

  const loadGitStatus = async () => {
    const dir = cwd();
    if (!dir) {
      gitStatus.set({
        isRepo: false,
        isWorktree: false,
        files: [],
        totalAdded: 0,
        totalRemoved: 0,
        remoteDegraded: false,
        reason: "当前会话未绑定本地代码目录",
      });
      return;
    }
    gitLoading.set(true);
    try {
      const res = await call<GitStatusPayload>("v1.git.status", {
        cwd: dir,
        machineId: machineId(),
      });
      gitStatus.set(res);
      if (res.files.length > 0 && !selectedFile()) {
        void loadFileDiff(res.files[0].path);
      }
    } catch (err: any) {
      gitNotice.set(String(err?.message || err));
    } finally {
      gitLoading.set(false);
    }
  };

  const loadFileDiff = async (path: string) => {
    selectedFile.set(path);
    commentLine.set(null);
    diffLoading.set(true);
    try {
      const res = await call<{ diff: string }>("v1.git.diff", {
        cwd: cwd(),
        path,
        machineId: machineId(),
      });
      diffText.set(res?.diff ?? "");
    } catch (err: any) {
      diffText.set(`加载 Diff 失败: ${String(err?.message || err)}`);
    } finally {
      diffLoading.set(false);
    }
  };

  const revertFile = async (path: string) => {
    gitNotice.set(null);
    try {
      await call("v1.git.revert_file", { cwd: cwd(), path });
      gitNotice.set(`已撤回 ${path}`);
      selectedFile.set(null);
      diffText.set("");
      await loadGitStatus();
    } catch (err: any) {
      gitNotice.set(String(err?.message || err));
    }
  };

  const sendInlineComment = async () => {
    const target = commentLine();
    const note = commentDraft().trim();
    const cid = conv()?.id;
    if (!target || !note || !cid) return;
    const prompt = `[Diff Review · ${target.file}:L${target.lineIdx + 1}]\n\`\`\`\n${target.lineText}\n\`\`\`\n${note}`;
    commentLine.set(null);
    commentDraft.set("");
    await agent.send({ conversationId: cid, text: prompt, scope: "code" }).catch(() => {});
  };

  const removeWorktree = async (force = false) => {
    const dir = cwd();
    if (!dir) return;
    gitNotice.set(null);
    try {
      await call("v1.git.worktree.remove", { worktreePath: dir, force });
      gitNotice.set("已清理隔离 Worktree");
    } catch (err: any) {
      gitNotice.set(String(err?.message || err));
    }
  };

  const ensureTerminalAttached = async () => {
    if (termId()) return termId()!;
    const res = await call<any>("v1.terminal.attach", { cwd: cwd() });
    const id = String(res?.terminalId || res?.terminal_id || "term-local");
    termId.set(id);
    return id;
  };

  const runTerminalCommand = async () => {
    const cmd = termCmd().trim();
    if (!cmd || termBusy()) return;
    termCmd.set("");
    termBusy.set(true);
    const id = await ensureTerminalAttached().catch(() => "term-local");
    termLines.update((prev) => [
      ...prev.slice(-150),
      { id: `c-${Date.now()}`, kind: "cmd", text: `$ ${cmd}` },
    ]);
    try {
      const res = await call<any>("v1.terminal.input", {
        terminalId: id,
        data: cmd,
        cwd: cwd(),
      });
      if (res?.stdout) {
        termLines.update((prev) => [
          ...prev.slice(-150),
          { id: `o-${Date.now()}`, kind: "out", text: String(res.stdout) },
        ]);
      }
      if (res?.stderr) {
        termLines.update((prev) => [
          ...prev.slice(-150),
          { id: `e-${Date.now()}`, kind: "err", text: String(res.stderr) },
        ]);
      }
    } catch (err: any) {
      termLines.update((prev) => [
        ...prev.slice(-150),
        { id: `err-${Date.now()}`, kind: "err", text: String(err?.message || err) },
      ]);
    } finally {
      termBusy.set(false);
    }
  };

  const loadArtifacts = async () => {
    const cid = conv()?.id;
    if (!cid) return;
    try {
      const res = await call<any>("v1.artifacts.list", { conversationId: cid });
      const items: ArtifactSummary[] = Array.isArray(res?.items) ? res.items : [];
      artifacts.set(items);
      if (items.length > 0 && !activeArtifact()) {
        const full = await call<ArtifactFull>("v1.artifacts.get", {
          conversationId: cid,
          artifactId: items[0].id,
        }).catch(() => null);
        if (full) activeArtifact.set(full);
      }
    } catch {}
  };

  effect(() => {
    const tab = activeTab();
    void cwd();
    void conv()?.id;
    if (tab === "changes") void loadGitStatus();
    else if (tab === "artifacts") void loadArtifacts();
  });

  const isChatMode = () => workspace.mode() === "chat" || panelProps.mode === "artifacts";
  const TABS: Array<{ id: ToolboxTab; label: string; icon: IconName }> = isChatMode()
    ? [
        { id: "artifacts", label: "Artifacts", icon: "artifacts" },
        { id: "preview", label: "Preview", icon: "monitor" },
      ]
    : [
        { id: "changes", label: "Changes", icon: "gitBranch" },
        { id: "terminal", label: "Terminal", icon: "terminal" },
        { id: "preview", label: "Preview", icon: "monitor" },
      ];

  const diffLines = () => diffText().split("\n");

  return (
    <View
      testID="toolbox"
      class="flex-1 flex-col min-w-0 min-h-0"
      style={{ backgroundColor: colors.chrome }}
    >
      {/* Tab Header */}
      <View
        testID="toolbox-header"
        class="flex-row items-center justify-between px-2 py-1.5 border-b gap-1"
        style={{ borderColor: colors.border }}
      >
        <View class="flex-row items-center gap-1">
          {TABS.map((t) => {
            const active = () => activeTab() === t.id;
            return (
              <Button
                testID={`toolbox-tab-${t.id}`}
                class="h-7 px-2 rounded-md flex-row items-center gap-1"
                style={{
                  backgroundColor: active() ? colors.surface : "transparent",
                  color: colors.muted,
                }}
                hoverStyle={{ backgroundColor: colors.hover }}
                onPress={() => activeTab.set(t.id)}
              >
                <Icon name={t.icon} size={13} color={active() ? colors.foreground : colors.muted} />
                <Text
                  class="text-xs font-medium"
                  style={{ color: active() ? colors.foreground : colors.muted }}
                >
                  {t.label}
                </Text>
              </Button>
            );
          })}
        </View>
        <If when={activeTab() === "changes"}>
          <Button
            testID="toolbox-git-refresh"
            class="h-6 px-2 rounded"
            style={{ backgroundColor: "transparent", color: colors.muted }}
            hoverStyle={{ backgroundColor: colors.hover }}
            onPress={() => void loadGitStatus()}
          >
            <Text class="font-mono" style={{ fontSize: 10, color: colors.muted }}>
              {gitLoading() ? "…" : "Refresh"}
            </Text>
          </Button>
        </If>
      </View>

      {/* 1. Changes / Diff Tab */}
      <If when={activeTab() === "changes"}>
        <View testID="toolbox-changes-pane" class="flex-1 flex-col min-h-0">
          <If when={Boolean(gitNotice())}>
            <View
              class="px-3 py-1.5 border-b"
              style={{ backgroundColor: colors.surface, borderColor: colors.border }}
            >
              <Text class="text-xs" style={{ color: colors.working }}>
                {gitNotice() || ""}
              </Text>
            </View>
          </If>

          <If when={gitStatus()?.remoteDegraded}>
            <View class="p-3 flex-col gap-1.5">
              <Text class="text-xs font-medium" style={{ color: colors.working }}>
                {gitStatus()?.reason || "远程节点暂未开放 Git Diff RPC"}
              </Text>
              <Text class="font-mono text-xs" style={{ color: colors.muted }}>
                {`Agent 统计：+${conv()?.diff_added ?? 0} -${conv()?.diff_removed ?? 0}`}
              </Text>
            </View>
          </If>

          <If when={!gitStatus()?.remoteDegraded}>
            {/* Branch / Worktree header */}
            <View
              class="flex-row items-center justify-between px-3 py-1.5 border-b gap-2"
              style={{ borderColor: colors.border, backgroundColor: colors.surface }}
            >
              <View class="flex-row items-center gap-1.5 min-w-0 flex-1">
                <Icon
                  name={gitStatus()?.isWorktree ? "gitFork" : "gitBranch"}
                  size={12}
                  color={colors.accent}
                />
                <Text class="font-mono text-xs" numberOfLines={1} style={{ color: colors.foreground }}>
                  {gitStatus()?.branch || "No repo"}
                </Text>
                <If when={Boolean(gitStatus()?.isWorktree)}>
                  <View
                    class="px-1.5 py-0.5 rounded"
                    style={{ backgroundColor: colors.selected }}
                  >
                    <Text class="font-mono" style={{ fontSize: 9.5, color: colors.accent }}>
                      Worktree
                    </Text>
                  </View>
                </If>
              </View>
              <View class="flex-row items-center gap-2">
                <Text class="font-mono" style={{ fontSize: 10.5, color: colors.done }}>
                  {`+${gitStatus()?.totalAdded ?? 0}`}
                </Text>
                <Text class="font-mono" style={{ fontSize: 10.5, color: colors.blocked }}>
                  {`-${gitStatus()?.totalRemoved ?? 0}`}
                </Text>
                <If when={Boolean(gitStatus()?.isWorktree)}>
                  <Button
                    testID="worktree-cleanup-btn"
                    class="px-1.5 py-0.5 rounded border"
                    style={{
                      backgroundColor: "transparent",
                      color: colors.muted,
                      borderColor: colors.border,
                    }}
                    hoverStyle={{ backgroundColor: colors.hover }}
                    onPress={() => void removeWorktree(false)}
                  >
                    <Text class="font-mono" style={{ fontSize: 9.5, color: colors.muted }}>
                      清理 WT
                    </Text>
                  </Button>
                </If>
              </View>
            </View>

            {/* File list */}
            <Scroll style={{ maxHeight: 160 }}>
              <View class="flex-col p-2 gap-1 border-b" style={{ borderColor: colors.border }}>
                <If
                  when={(gitStatus()?.files?.length ?? 0) > 0}
                  else={
                    <Text class="text-xs px-1 py-2" style={{ color: colors.dim }}>
                      {gitStatus()?.reason || "当前工作区干净，暂无未提交变更。"}
                    </Text>
                  }
                >
                  <Each of={gitStatus()?.files ?? []} key={(f) => f.path}>
                    {(file) => {
                      const active = () => selectedFile() === file().path;
                      return (
                        <View
                          testID={`diff-file-${file().path}`}
                          class="flex-row items-center justify-between gap-1 px-2 py-1 rounded-md"
                          style={{
                            backgroundColor: active() ? colors.selected : "transparent",
                          }}
                        >
                          <Button
                            class="flex-1 min-w-0 flex-row items-center justify-start gap-1.5"
                            style={{ backgroundColor: "transparent", color: colors.muted }}
                            hoverStyle={{ backgroundColor: colors.hover }}
                            onPress={() => void loadFileDiff(file().path)}
                          >
                            <Text
                              class="font-mono"
                              style={{
                                fontSize: 10,
                                color: file().untracked ? colors.done : colors.working,
                              }}
                            >
                              {file().status}
                            </Text>
                            <Text
                              class="font-mono text-xs flex-1"
                              numberOfLines={1}
                              style={{ color: colors.foreground }}
                            >
                              {file().path}
                            </Text>
                          </Button>
                          <View class="flex-row items-center gap-1.5">
                            <Text class="font-mono" style={{ fontSize: 10, color: colors.done }}>
                              {`+${file().added}`}
                            </Text>
                            <Text class="font-mono" style={{ fontSize: 10, color: colors.blocked }}>
                              {`-${file().removed}`}
                            </Text>
                            <Button
                              testID={`diff-revert-${file().path}`}
                              class="w-5 h-5"
                              style={{ backgroundColor: "transparent", color: colors.muted }}
                              hoverStyle={{ backgroundColor: colors.hover }}
                              accessibilityLabel={`撤回 ${file().path}`}
                              onPress={() => void revertFile(file().path)}
                            >
                              <Icon name="back" size={11} color={colors.muted} />
                            </Button>
                          </View>
                        </View>
                      );
                    }}
                  </Each>
                </If>
              </View>
            </Scroll>

            {/* Line-level Diff viewer with click-to-comment feedback loop */}
            <Scroll class="flex-1">
              <View class="flex-col p-2 font-mono">
                <If when={diffLoading()}>
                  <Text class="text-xs p-2" style={{ color: colors.muted }}>
                    正在加载 Diff…
                  </Text>
                </If>
                <If when={!diffLoading() && Boolean(selectedFile())}>
                  <Text class="text-xs px-1 pb-1" style={{ color: colors.dim }}>
                    点击任意代码行即可留评并一键回灌当前 Thread
                  </Text>
                  <Each of={diffLines().map((text, idx) => ({ idx, text }))} key={(l) => String(l.idx)}>
                    {(line) => {
                      const isAdd = () => line().text.startsWith("+") && !line().text.startsWith("+++");
                      const isDel = () => line().text.startsWith("-") && !line().text.startsWith("---");
                      const isHunk = () => line().text.startsWith("@@");
                      return (
                        <Button
                          class="w-full px-1.5 py-0.5 rounded flex-row items-start justify-start"
                          style={{
                            backgroundColor: isAdd()
                              ? colors.surface
                              : isDel()
                                ? colors.raised
                                : "transparent",
                            color: colors.muted,
                          }}
                          hoverStyle={{ backgroundColor: colors.hover }}
                          onPress={() => {
                            const f = selectedFile();
                            if (f) {
                              commentLine.set({
                                file: f,
                                lineIdx: line().idx,
                                lineText: line().text,
                              });
                            }
                          }}
                        >
                          <Text
                            class="font-mono"
                            style={{
                              fontSize: 10.5,
                              color: isAdd()
                                ? colors.done
                                : isDel()
                                  ? colors.blocked
                                  : isHunk()
                                    ? colors.accent
                                    : colors.foreground,
                            }}
                          >
                            {line().text || " "}
                          </Text>
                        </Button>
                      );
                    }}
                  </Each>
                </If>
              </View>
            </Scroll>

            {/* Inline line-comment composer */}
            <If when={Boolean(commentLine())}>
              <View
                testID="diff-inline-comment-box"
                class="flex-col gap-1.5 p-2.5 border-t"
                style={{ borderColor: colors.border, backgroundColor: colors.surface }}
              >
                <View class="flex-row items-center justify-between">
                  <Text class="font-mono" style={{ fontSize: 10, color: colors.accent }}>
                    {`留评 ${commentLine()?.file}:L${(commentLine()?.lineIdx ?? 0) + 1}`}
                  </Text>
                  <Button
                    class="w-5 h-5"
                    style={{ backgroundColor: "transparent", color: colors.muted }}
                    hoverStyle={{ backgroundColor: colors.hover }}
                    onPress={() => commentLine.set(null)}
                  >
                    <Icon name="close" size={11} color={colors.muted} />
                  </Button>
                </View>
                <View class="flex-row items-center gap-1.5">
                  <Input
                    testID="diff-inline-comment-input"
                    autoFocus
                    value={commentDraft()}
                    placeholder="输入评审意见并回灌当前对话…"
                    class="flex-1 text-xs px-2 py-1 rounded border"
                    style={{
                      backgroundColor: colors.input,
                      borderColor: colors.border,
                      color: colors.foreground,
                      placeholderColor: colors.dim,
                    }}
                    onChange={(e) => commentDraft.set(e.value)}
                    onSubmit={() => void sendInlineComment()}
                  />
                  <Button
                    testID="diff-inline-comment-send"
                    class="px-2.5 py-1 rounded"
                    style={{ backgroundColor: colors.accent, color: colors.accent_foreground }}
                    hoverStyle={{ opacity: 0.9 }}
                    onPress={() => void sendInlineComment()}
                  >
                    <Text class="text-xs" style={{ color: colors.accent_foreground }}>
                      发送
                    </Text>
                  </Button>
                </View>
              </View>
            </If>
          </If>
        </View>
      </If>

      {/* 2. Interactive Terminal Tab */}
      <If when={activeTab() === "terminal"}>
        <View testID="toolbox-terminal-pane" class="flex-1 flex-col min-h-0">
          <View
            class="flex-row items-center justify-between px-3 py-1.5 border-b"
            style={{ borderColor: colors.border, backgroundColor: colors.surface }}
          >
            <Text class="font-mono" style={{ fontSize: 10.5, color: colors.muted }} numberOfLines={1}>
              {cwd() || "local shell"}
            </Text>
            <Button
              class="px-1.5 py-0.5 rounded"
              style={{ backgroundColor: "transparent", color: colors.muted }}
              hoverStyle={{ backgroundColor: colors.hover }}
              onPress={() => termLines.set([])}
            >
              <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                Clear
              </Text>
            </Button>
          </View>
          <Scroll class="flex-1">
            <View class="flex-col p-2.5 gap-1">
              <If
                when={termLines().length > 0}
                else={
                  <Text class="font-mono text-xs" style={{ color: colors.dim }}>
                    输入命令在当前工作目录/Worktree 中执行（如 `git status`、`cargo test`）…
                  </Text>
                }
              >
                <Each of={termLines()} key={(l) => l.id}>
                  {(line) => (
                    <Text
                      class="font-mono text-xs"
                      style={{
                        color:
                          line().kind === "cmd"
                            ? colors.accent
                            : line().kind === "err"
                              ? colors.blocked
                              : colors.foreground,
                      }}
                    >
                      {line().text}
                    </Text>
                  )}
                </Each>
              </If>
            </View>
          </Scroll>
          <View
            class="flex-row items-center gap-1.5 p-2 border-t"
            style={{ borderColor: colors.border, backgroundColor: colors.background }}
          >
            <Text class="font-mono text-xs" style={{ color: colors.accent }}>
              $
            </Text>
            <Input
              testID="toolbox-terminal-input"
              value={termCmd()}
              placeholder="输入 Shell 命令并回车…"
              class="flex-1 font-mono text-xs px-2 py-1 rounded border"
              style={{
                backgroundColor: colors.input,
                borderColor: colors.border,
                color: colors.foreground,
                placeholderColor: colors.dim,
              }}
              onChange={(e) => termCmd.set(e.value)}
              onSubmit={() => void runTerminalCommand()}
            />
            <Button
              testID="toolbox-terminal-run"
              disabled={termBusy() || !termCmd().trim()}
              class="px-2.5 py-1 rounded"
              style={{ backgroundColor: colors.accent, color: colors.accent_foreground }}
              hoverStyle={{ opacity: 0.9 }}
              onPress={() => void runTerminalCommand()}
            >
              <Text class="text-xs" style={{ color: colors.accent_foreground }}>
                {termBusy() ? "…" : "Run"}
              </Text>
            </Button>
          </View>
        </View>
      </If>

      {/* 3. Preview / Browser Tab */}
      <If when={activeTab() === "preview"}>
        <View testID="toolbox-preview-pane" class="flex-1 flex-col min-h-0">
          <View
            class="flex-row items-center gap-1.5 p-2 border-b"
            style={{ borderColor: colors.border, backgroundColor: colors.surface }}
          >
            <Input
              testID="toolbox-preview-url"
              value={previewInput()}
              placeholder="http://127.0.0.1:3000"
              class="flex-1 font-mono text-xs px-2 py-1 rounded border"
              style={{
                backgroundColor: colors.input,
                borderColor: colors.border,
                color: colors.foreground,
                placeholderColor: colors.dim,
              }}
              onChange={(e) => previewInput.set(e.value)}
              onSubmit={() => {
                previewUrl.set(previewInput().trim() || "http://127.0.0.1:3000");
                previewKey.update((k) => k + 1);
              }}
            />
            <Button
              class="px-2 py-1 rounded border"
              style={{
                backgroundColor: colors.surface,
                borderColor: colors.border,
                color: colors.foreground,
              }}
              hoverStyle={{ backgroundColor: colors.hover }}
              onPress={() => {
                previewUrl.set(previewInput().trim() || "http://127.0.0.1:3000");
                previewKey.update((k) => k + 1);
              }}
            >
              <Text class="text-xs" style={{ color: colors.foreground }}>
                Go
              </Text>
            </Button>
            <Link href={previewUrl()} openWith="system" class="text-sm" style={{ color: colors.accent }}>
              <Text class="text-xs" style={{ color: colors.accent }}>
                新标签页 ↗
              </Text>
            </Link>
          </View>
          <View class="flex-1 flex-col items-center justify-center p-4 gap-2">
            <Icon name="monitor" size={24} color={colors.muted} />
            <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
              {`预览目标：${previewUrl()}`}
            </Text>
            <Text class="text-xs" style={{ color: colors.muted, textAlign: "center" }}>
              仅放行本机 localhost / 127.0.0.1 预览；若目标站点配置了 X-Frame-Options 或 CSP 禁止嵌入，请点击右上角「新标签页 ↗」直接打开。
            </Text>
          </View>
        </View>
      </If>

      {/* 4. Artifacts Tab (Chat mode) */}
      <If when={activeTab() === "artifacts"}>
        <View testID="toolbox-artifacts-pane" class="flex-1 flex-col min-h-0">
          <View
            class="flex-row items-center justify-between px-3 py-1.5 border-b"
            style={{ borderColor: colors.border, backgroundColor: colors.surface }}
          >
            <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
              {activeArtifact()?.title || "Artifacts"}
            </Text>
            <If when={Boolean(activeArtifact())}>
              <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                {`${activeArtifact()?.kind} · v${activeArtifact()?.version}`}
              </Text>
            </If>
          </View>
          <If when={artifacts().length > 1}>
            <Scroll horizontal>
              <View class="flex-row items-center gap-1 px-2 py-1 border-b" style={{ borderColor: colors.border }}>
                <Each of={artifacts()} key={(a) => a.id}>
                  {(art) => (
                    <Button
                      class="px-2 py-0.5 rounded"
                      style={{
                        backgroundColor:
                          activeArtifact()?.id === art().id ? colors.selected : "transparent",
                        color: colors.muted,
                      }}
                      hoverStyle={{ backgroundColor: colors.hover }}
                      onPress={async () => {
                        const cid = conv()?.id;
                        if (!cid) return;
                        const full = await call<ArtifactFull>("v1.artifacts.get", {
                          conversationId: cid,
                          artifactId: art().id,
                        }).catch(() => null);
                        if (full) activeArtifact.set(full);
                      }}
                    >
                      <Text class="text-xs" style={{ color: colors.foreground }}>
                        {art().title}
                      </Text>
                    </Button>
                  )}
                </Each>
              </View>
            </Scroll>
          </If>
          <Scroll class="flex-1">
            <View class="flex-col p-3 gap-2">
              <If
                when={Boolean(activeArtifact())}
                else={
                  <Text class="text-xs" style={{ color: colors.muted }}>
                    当前对话尚未产出 Artifact。产出文档、图表或 HTML/SVG 交互原型后将自动在此展示。
                  </Text>
                }
              >
                <If when={activeArtifact()?.kind === "html" || activeArtifact()?.kind === "svg"}>
                  <View
                    class="px-2.5 py-1.5 rounded-lg border"
                    style={{ backgroundColor: colors.surface, borderColor: colors.border }}
                  >
                    <Text class="font-mono" style={{ fontSize: 10, color: colors.accent }}>
                      隔离沙箱预览（无宿主桥接、无外网访问）
                    </Text>
                  </View>
                </If>
                <View
                  testID="artifact-content-body"
                  class="p-3 rounded-lg border"
                  style={{ backgroundColor: colors.background, borderColor: colors.border }}
                >
                  <Text class="font-mono text-xs" style={{ color: colors.foreground }}>
                    {activeArtifact()?.content || ""}
                  </Text>
                </View>
              </If>
            </View>
          </Scroll>
        </View>
      </If>
    </View>
  );
}
