import { Scroll, signal, Text, View } from "nsh";
import { Button, Input, Select } from "nsh/base";
import {
  agent,
  call,
  onCleanup,
  onHostEvent,
  theme,
  usePanelProps,
  type AgentState,
} from "ewe";
import { Icon } from "ewe/ui";

type MemoryKind = "decision" | "fact" | "lesson" | "archive";

type MemorySource = {
  conversationId: string;
  messageId?: string | null;
  note?: string | null;
};

type MemoryEntry = {
  slug: string;
  kind: MemoryKind;
  line: string;
  body: string;
  source?: MemorySource | null;
  updated: number;
};

type MemoryDiffPair = {
  slug: string;
  before: MemoryEntry;
  after: MemoryEntry;
};

type MemoryCandidateDiff = {
  projectId: string;
  hasCandidate: boolean;
  summary: string;
  instructions?: string | null;
  createdAt?: number | null;
  currentCount: number;
  candidateCount: number;
  added: MemoryEntry[];
  updated: MemoryDiffPair[];
  removed: MemoryEntry[];
  unchangedCount: number;
};

type ProjectItem = {
  id: string;
  name: string;
};

const BUILTIN_SCOPES = [
  { value: "global", title: "Global (通用)" },
  { value: "ewe", title: "ewe (@ewe)" },
] as const;

const KIND_FILTERS: Array<{ value: "all" | MemoryKind; label: string }> = [
  { value: "all", label: "All" },
  { value: "decision", label: "Decision" },
  { value: "fact", label: "Fact" },
  { value: "lesson", label: "Lesson" },
  { value: "archive", label: "Archive" },
];

const KIND_SELECT_ITEMS = [
  { value: "decision", title: "decision" },
  { value: "fact", title: "fact" },
  { value: "lesson", title: "lesson" },
  { value: "archive", title: "archive" },
];

function formatDate(ts: number): string {
  if (!ts) return "";
  try {
    return new Date(ts * 1000).toISOString().slice(0, 10);
  } catch {
    return "";
  }
}

function kindColor(kind: MemoryKind) {
  const c = theme();
  if (kind === "decision") return c.accent;
  if (kind === "lesson") return c.working;
  if (kind === "archive") return c.muted;
  return c.done;
}

function buildDreamPrompt(scope: string, count: number): string {
  return [
    `[Memory Dream Consolidation · scope=${scope} (${count}/150)]`,
    `请对作用域 \`${scope}\` 的长期记忆做一次重写式整理（Dreaming）：`,
    `1. 先运行 \`ewe memory get --scope ${scope} --json\` 读取全部现有条目；`,
    `2. 结合近期对话与当前仓库事实，合并重复条目、修正或清理过时/矛盾内容，保留有效 \`source\` 溯源并归档重要长文为 \`archive\`；`,
    `3. 保持每条 \`slug\` 为合法 kebab-case（≤48 字符）、\`line\` 为单行（≤120 字符）、总条数 ≤150；`,
    `4. 通过 \`ewe memory candidate save --scope ${scope} --summary "<简述本次整理要点>" --entries-file <tmp.json>\` 写入独立候选存储，并运行 \`ewe memory candidate diff --scope ${scope}\` 汇报变更摘要；`,
    `5. **切勿直接修改主存储或执行 \`candidate apply\`**，等我在 @ewe Memory 面板审阅 Diff 后确认生效。`,
  ].join("\n");
}

export default function Memory() {
  const params = usePanelProps<{ scope?: string }>();
  const initialScope =
    typeof params.scope === "string" && params.scope !== "project" ? params.scope : "global";

  const projects = signal<ProjectItem[]>([]);
  const activeConversationId = signal<string>("");
  const activeConvScope = signal<string>(initialScope);
  const selectedScope = signal<string>(initialScope);
  const entries = signal<MemoryEntry[]>([]);
  const limit = signal<number>(150);
  const candidateDiff = signal<MemoryCandidateDiff | null>(null);

  const viewMode = signal<"entries" | "candidate">("entries");
  const kindFilter = signal<"all" | MemoryKind>("all");
  const expandedSlug = signal<string | null>(null);
  const loading = signal(false);
  const busy = signal(false);
  const errorText = signal<string | null>(null);
  const noticeText = signal<string | null>(null);

  const editorMode = signal<"closed" | "add" | "edit">("closed");
  const formSlug = signal("");
  const formKind = signal<MemoryKind>("decision");
  const formLine = signal("");
  const formBody = signal("");
  let disposed = false;

  const loadScopeMemory = async (scope: string | null) => {
    if (!scope) {
      entries.set([]);
      candidateDiff.set(null);
      return;
    }
    loading.set(true);
    errorText.set(null);
    try {
      const [memRes, candRes] = await Promise.all([
        call<any>("v1.memory.get", { scope }),
        call<MemoryCandidateDiff>("v1.memory.candidate.get", { scope }),
      ]);
      if (disposed) return;
      entries.set(Array.isArray(memRes?.entries) ? memRes.entries : []);
      if (typeof memRes?.limit === "number") limit.set(memRes.limit);
      candidateDiff.set(candRes ?? null);
      if (!candRes?.hasCandidate && viewMode() === "candidate") {
        viewMode.set("entries");
      }
    } catch (err: any) {
      if (!disposed) errorText.set(String(err?.message ?? err ?? "Failed to load memory"));
    } finally {
      if (!disposed) loading.set(false);
    }
  };

  const syncFromAgent = (state: AgentState | null) => {
    if (disposed) return;
    if (typeof state?.activeConversationId === "string") {
      activeConversationId.set(state.activeConversationId);
    }
    const conv = state?.conversation;
    const convProj =
      typeof conv?.project_id === "string" && conv.project_id.trim()
        ? conv.project_id.trim()
        : null;
    const isEweBot =
      typeof conv?.active_bot_tag === "string" &&
      conv.active_bot_tag.trim().toLowerCase() === "ewe";
    const derivedScope = convProj ?? (isEweBot ? "ewe" : "global");
    const prevScope = activeConvScope();
    activeConvScope.set(derivedScope);
    if (selectedScope() === prevScope && selectedScope() !== derivedScope) {
      selectedScope.set(derivedScope);
      void loadScopeMemory(derivedScope);
    }
  };

  const refreshAll = async () => {
    loading.set(true);
    errorText.set(null);
    try {
      const [projList, agentState] = await Promise.all([
        call<any>("v1.projects.list", {}).catch(() => []),
        agent.getActive().catch(() => null),
      ]);
      if (disposed) return;
      const list: ProjectItem[] = Array.isArray(projList)
        ? projList
            .filter((p: any) => typeof p?.id === "string")
            .map((p: any) => ({ id: p.id, name: String(p.name || p.id) }))
        : [];
      projects.set(list);
      if (agentState) syncFromAgent(agentState);
      await loadScopeMemory(selectedScope());
    } catch (err: any) {
      if (!disposed) errorText.set(String(err?.message ?? err ?? "Failed to load memory state"));
    } finally {
      if (!disposed) loading.set(false);
    }
  };

  const openAddForm = () => {
    editorMode.set("add");
    formSlug.set("");
    formKind.set("decision");
    formLine.set("");
    formBody.set("");
    errorText.set(null);
    noticeText.set(null);
  };

  const openEditForm = (entry: MemoryEntry) => {
    editorMode.set("edit");
    formSlug.set(entry.slug);
    formKind.set(entry.kind);
    formLine.set(entry.line);
    formBody.set(entry.body);
    errorText.set(null);
    noticeText.set(null);
  };

  const saveForm = async () => {
    const scope = selectedScope();
    if (!scope || busy()) return;
    const slug = formSlug().trim();
    const line = formLine().trim();
    const body = formBody();
    const kind = formKind();
    if (!slug || !line) {
      errorText.set("slug 与 line 不能为空");
      return;
    }
    busy.set(true);
    errorText.set(null);
    noticeText.set(null);
    try {
      const op =
        editorMode() === "add"
          ? { op: "add", slug, kind, line, body }
          : { op: "update", slug, kind, line, body };
      const res = await call<any>("v1.memory.mutate", {
        scope,
        ops: [op],
      });
      if (disposed) return;
      const wasAdd = editorMode() === "add";
      if (Array.isArray(res?.entries)) {
        entries.set(res.entries);
      }
      editorMode.set("closed");
      expandedSlug.set(slug);
      noticeText.set(wasAdd ? `已新增 ${slug}` : `已更新 ${slug}`);
    } catch (err: any) {
      if (!disposed) errorText.set(String(err?.message ?? err ?? "保存失败"));
    } finally {
      if (!disposed) busy.set(false);
    }
  };

  const deleteEntry = async (slug: string) => {
    const scope = selectedScope();
    if (!scope || busy()) return;
    busy.set(true);
    errorText.set(null);
    noticeText.set(null);
    try {
      const res = await call<any>("v1.memory.mutate", {
        scope,
        ops: [{ op: "delete", slug }],
      });
      if (disposed) return;
      if (Array.isArray(res?.entries)) {
        entries.set(res.entries);
      }
      if (expandedSlug() === slug) expandedSlug.set(null);
      noticeText.set(`已删除 ${slug}`);
    } catch (err: any) {
      if (!disposed) errorText.set(String(err?.message ?? err ?? "删除失败"));
    } finally {
      if (!disposed) busy.set(false);
    }
  };

  const triggerDream = async () => {
    const scope = selectedScope();
    if (!scope || busy()) return;
    busy.set(true);
    errorText.set(null);
    noticeText.set(null);
    try {
      const convId = activeConversationId().trim();
      await agent.send({
        ...(convId ? { conversationId: convId } : {}),
        text: buildDreamPrompt(scope, entries().length),
      });
      if (!disposed) {
        noticeText.set(
          `已向当前会话发起 ${scope} 记忆整理（Dream），完成后可切到 Candidate 审阅 Diff`,
        );
      }
    } catch (err: any) {
      if (!disposed) errorText.set(String(err?.message ?? err ?? "发起 Dream 整理失败"));
    } finally {
      if (!disposed) busy.set(false);
    }
  };

  const applyCandidate = async () => {
    const scope = selectedScope();
    if (!scope || busy()) return;
    busy.set(true);
    errorText.set(null);
    noticeText.set(null);
    try {
      await call("v1.memory.candidate.apply", { scope });
      if (disposed) return;
      viewMode.set("entries");
      noticeText.set("已应用候选整理到 Memory");
      await loadScopeMemory(scope);
    } catch (err: any) {
      if (!disposed) errorText.set(String(err?.message ?? err ?? "应用候选失败"));
    } finally {
      if (!disposed) busy.set(false);
    }
  };

  const discardCandidate = async () => {
    const scope = selectedScope();
    if (!scope || busy()) return;
    busy.set(true);
    errorText.set(null);
    noticeText.set(null);
    try {
      await call("v1.memory.candidate.discard", { scope });
      if (disposed) return;
      viewMode.set("entries");
      noticeText.set("已丢弃候选整理");
      await loadScopeMemory(scope);
    } catch (err: any) {
      if (!disposed) errorText.set(String(err?.message ?? err ?? "丢弃候选失败"));
    } finally {
      if (!disposed) busy.set(false);
    }
  };

  onHostEvent("v1.projects.changed", (payload: any) => {
    if (!disposed && Array.isArray(payload)) {
      projects.set(
        payload
          .filter((p: any) => typeof p?.id === "string")
          .map((p: any) => ({ id: p.id, name: String(p.name || p.id) })),
      );
    }
  });
  onHostEvent("v1.memory.changed", () => {
    if (!disposed && selectedScope()) {
      void loadScopeMemory(selectedScope());
    }
  });
  const offAgent = agent.onChange(syncFromAgent);
  onCleanup(() => {
    disposed = true;
    offAgent();
  });

  void refreshAll();

  const filteredEntries = () => {
    const filter = kindFilter();
    const list = entries();
    if (filter === "all") return list;
    return list.filter((e) => e.kind === filter);
  };

  const scopeOptions = () => {
    const opts: Array<{ value: string; title: string }> = [
      ...BUILTIN_SCOPES.map((s) => ({ value: s.value, title: s.title })),
    ];
    for (const p of projects()) {
      if (!opts.some((o) => o.value === p.id)) {
        opts.push({ value: p.id, title: `${p.name} (${p.id})` });
      }
    }
    const cur = selectedScope();
    if (cur && !opts.some((o) => o.value === cur)) {
      opts.push({ value: cur, title: cur });
    }
    return opts;
  };

  const hasCandidate = () => Boolean(candidateDiff()?.hasCandidate);

  return (
    <View
      testID="memory-panel"
      class="flex-1 flex-col border-l"
      style={{
        backgroundColor: theme().chrome,
        borderColor: theme().border,
      }}
    >
      <View class="flex-col px-3 py-2 border-b gap-2" style={{ borderColor: theme().border }}>
        <View class="flex-row items-center justify-between gap-2">
          <View class="flex-row items-center gap-1.5">
            <Text class="text-xs font-medium" style={{ color: theme().foreground }}>
              Memory
            </Text>
            <Text class="text-xs" style={{ color: theme().muted }}>
              {`${entries().length}/${limit()}`}
            </Text>
          </View>
          <View class="flex-row items-center gap-1">
            <Button
              testID="memory-add-btn"
              class="px-2 py-1 rounded-md"
              style={{
                backgroundColor: theme().surface,
                borderColor: theme().border,
                color: theme().foreground,
              }}
              hoverStyle={{ backgroundColor: theme().hover }}
              onPress={openAddForm}
            >
              <Text class="text-xs" style={{ color: theme().foreground }}>
                + Add
              </Text>
            </Button>
            <Button
              testID="memory-dream-btn"
              class="px-2 py-1 rounded-md"
              style={{
                backgroundColor: theme().surface,
                borderColor: theme().border,
                color: theme().foreground,
              }}
              hoverStyle={{ backgroundColor: theme().hover }}
              disabled={busy() || entries().length === 0}
              onPress={() => void triggerDream()}
            >
              <Text
                class="text-xs"
                style={{
                  color: entries().length === 0 ? theme().dim : theme().accent,
                }}
              >
                Dream
              </Text>
            </Button>
            <Button
              testID="memory-refresh-btn"
              class="px-2 py-1 rounded-md"
              style={{ backgroundColor: "transparent", color: theme().muted }}
              hoverStyle={{ backgroundColor: theme().hover }}
              onPress={() => void loadScopeMemory(selectedScope())}
            >
              <Text class="text-xs" style={{ color: theme().muted }}>
                {loading() ? "..." : "Refresh"}
              </Text>
            </Button>
          </View>
        </View>

        <Select
          testID="memory-project-select"
          items={scopeOptions()}
          value={selectedScope()}
          placeholder="选择作用域"
          trigger={
            <View
              class="flex-row items-center gap-1.5 px-2 py-1 rounded-md"
              style={{ backgroundColor: "transparent" }}
            >
              <Text
                class="text-xs"
                style={{
                  color: selectedScope() ? theme().foreground : theme().muted,
                }}
              >
                {scopeOptions().find((item) => item.value === (selectedScope() ?? ""))?.title ||
                  "选择作用域"}
              </Text>
              <Icon name="chevronDown" size={13} color={theme().dim} />
            </View>
          }
          popupClass="rounded-lg border p-1"
          popupStyle={{
            width: 240,
            backgroundColor: theme().popover,
            borderColor: theme().border,
          }}
          itemClass="px-2.5 py-1.5 rounded-md"
          itemStyle={{ color: theme().foreground, fontSize: 13 }}
          onChange={(e) => {
            const val = e.value;
            if (!val) return;
            selectedScope.set(val);
            editorMode.set("closed");
            expandedSlug.set(null);
            void loadScopeMemory(val);
          }}
        />

        <View class="flex-row items-center gap-1">
          <Button
            testID="memory-tab-entries"
            class="px-2 py-1 rounded-md"
            style={{
              backgroundColor: viewMode() === "entries" ? theme().selected : "transparent",
              color: theme().muted,
            }}
            hoverStyle={{ backgroundColor: theme().hover }}
            onPress={() => viewMode.set("entries")}
          >
            <Text
              class="text-xs"
              style={{
                color: viewMode() === "entries" ? theme().foreground : theme().muted,
              }}
            >
              {`Entries (${entries().length})`}
            </Text>
          </Button>
          <Button
            testID="memory-tab-candidate"
            class="px-2 py-1 rounded-md"
            style={{
              backgroundColor:
                viewMode() === "candidate"
                  ? theme().selected
                  : hasCandidate()
                    ? theme().raised
                    : "transparent",
              color: theme().muted,
            }}
            hoverStyle={{ backgroundColor: theme().hover }}
            onPress={() => viewMode.set("candidate")}
          >
            <Text
              class="text-xs"
              style={{
                color: hasCandidate()
                  ? theme().working
                  : viewMode() === "candidate"
                    ? theme().foreground
                    : theme().muted,
              }}
            >
              {hasCandidate() ? "Candidate Diff ●" : "Candidate"}
            </Text>
          </Button>
        </View>
      </View>

      <If when={errorText() !== null}>
        <View
          testID="memory-error"
          class="px-3 py-2 border-b"
          style={{ backgroundColor: theme().surface, borderColor: theme().border }}
        >
          <Text class="text-xs" style={{ color: theme().blocked }}>
            {errorText() ?? ""}
          </Text>
        </View>
      </If>

      <If when={noticeText() !== null}>
        <View
          testID="memory-notice"
          class="px-3 py-1.5 border-b"
          style={{ backgroundColor: theme().surface, borderColor: theme().border }}
        >
          <Text class="text-xs" style={{ color: theme().done }}>
            {noticeText() ?? ""}
          </Text>
        </View>
      </If>

      <If when={editorMode() !== "closed"}>
        <View
          testID="memory-editor"
          class="flex-col gap-2 px-3 py-2.5 border-b"
          style={{ backgroundColor: theme().surface, borderColor: theme().border }}
        >
          <Text class="text-xs font-medium" style={{ color: theme().foreground }}>
            {editorMode() === "add" ? "新增 Memory 条目" : `编辑 ${formSlug()}`}
          </Text>
          <Input
            testID="memory-input-slug"
            value={formSlug()}
            disabled={editorMode() === "edit"}
            placeholder="slug (kebab-case, ≤48)"
            class="px-2.5 py-1.5 rounded-md border text-sm"
            style={{
              backgroundColor: theme().input,
              color: theme().foreground,
              borderColor: theme().border,
              placeholderColor: theme().dim,
            }}
            onChange={(e) => formSlug.set(e.value)}
          />
          <Select
            testID="memory-input-kind"
            items={KIND_SELECT_ITEMS}
            value={formKind()}
            trigger={
              <View
                class="flex-row items-center gap-1.5 px-2 py-1 rounded-md"
                style={{ backgroundColor: "transparent" }}
              >
                <Text
                  class="text-xs"
                  style={{
                    color: formKind() ? theme().foreground : theme().muted,
                  }}
                >
                  {KIND_SELECT_ITEMS.find((item) => item.value === (formKind() ?? ""))?.title ||
                    "Select"}
                </Text>
                <Icon name="chevronDown" size={13} color={theme().dim} />
              </View>
            }
            popupClass="rounded-lg border p-1"
            popupStyle={{
              width: 240,
              backgroundColor: theme().popover,
              borderColor: theme().border,
            }}
            itemClass="px-2.5 py-1.5 rounded-md"
            itemStyle={{ color: theme().foreground, fontSize: 13 }}
            onChange={(e) => {
              const v = e.value;
              if (v === "decision" || v === "fact" || v === "lesson" || v === "archive") {
                formKind.set(v);
              }
            }}
          />
          <Input
            testID="memory-input-line"
            value={formLine()}
            placeholder="单行摘要 (≤120 字符)"
            class="px-2.5 py-1.5 rounded-md border text-sm"
            style={{
              backgroundColor: theme().input,
              color: theme().foreground,
              borderColor: theme().border,
              placeholderColor: theme().dim,
            }}
            onChange={(e) => formLine.set(e.value)}
          />
          <Input
            testID="memory-input-body"
            value={formBody()}
            multiline
            placeholder="详细正文（普通 ≤2000，archive ≤10000）"
            class="px-2.5 py-1.5 rounded-md border text-sm"
            style={{
              backgroundColor: theme().input,
              color: theme().foreground,
              borderColor: theme().border,
              placeholderColor: theme().dim,
            }}
            onChange={(e) => formBody.set(e.value)}
          />
          <View class="flex-row items-center justify-end gap-1.5">
            <Button
              testID="memory-cancel-btn"
              class="px-2.5 py-1 rounded-md"
              style={{ backgroundColor: "transparent", color: theme().muted }}
              hoverStyle={{ backgroundColor: theme().hover }}
              onPress={() => editorMode.set("closed")}
            >
              <Text class="text-xs" style={{ color: theme().muted }}>
                Cancel
              </Text>
            </Button>
            <Button
              testID="memory-save-btn"
              class="px-2.5 py-1 rounded-md"
              style={{ backgroundColor: theme().accent, color: theme().accent_foreground }}
              hoverStyle={{ opacity: 0.9 }}
              disabled={busy()}
              onPress={() => void saveForm()}
            >
              <Text class="text-xs font-medium" style={{ color: theme().accent_foreground }}>
                {busy() ? "Saving..." : "Save"}
              </Text>
            </Button>
          </View>
        </View>
      </If>

      <Scroll class="flex-1">
        <View class="flex-col p-3 gap-2">
          <If when={viewMode() === "entries"}>
            <View class="flex-row items-center gap-1 flex-wrap">
              <Each of={KIND_FILTERS} key={(f) => f.value}>
                {(f) => {
                  const active = () => kindFilter() === f().value;
                  return (
                    <Button
                      testID={`memory-filter-${f().value}`}
                      class="px-2 py-0.5 rounded-md"
                      style={{
                        backgroundColor: active() ? theme().selected : "transparent",
                        color: theme().muted,
                      }}
                      hoverStyle={{ backgroundColor: theme().hover }}
                      onPress={() => kindFilter.set(f().value)}
                    >
                      <Text
                        class="text-xs"
                        style={{ color: active() ? theme().foreground : theme().muted }}
                      >
                        {f().label}
                      </Text>
                    </Button>
                  );
                }}
              </Each>
            </View>

            <If
              when={filteredEntries().length > 0}
              else={
                <View
                  testID="memory-empty"
                  class="rounded-lg border p-3 flex-col gap-1"
                  style={{
                    backgroundColor: theme().surface,
                    borderColor: theme().border,
                  }}
                >
                  <Text class="text-xs font-medium" style={{ color: theme().foreground }}>
                    {`作用域 ${selectedScope()} 暂无记忆条目`}
                  </Text>
                  <Text class="text-xs" style={{ color: theme().muted }}>
                    {`可点击右上角 + Add，或在终端使用 \`ewe memory add --scope ${selectedScope()} ...\` 写入。`}
                  </Text>
                </View>
              }
            >
              <Each of={filteredEntries()} key={(e) => e.slug}>
                {(item) => {
                  const isOpen = () => expandedSlug() === item().slug;
                  return (
                    <View
                      testID={`memory-entry-${item().slug}`}
                      class="rounded-lg border p-2.5 flex-col gap-1.5"
                      style={{
                        backgroundColor: theme().surface,
                        borderColor: theme().border,
                      }}
                    >
                      <Button
                        class="w-full flex-col items-stretch gap-1 p-0"
                        style={{ backgroundColor: "transparent", color: theme().muted }}
                        hoverStyle={{ backgroundColor: theme().hover }}
                        onPress={() => expandedSlug.set(isOpen() ? null : item().slug)}
                      >
                        <View class="flex-row items-center justify-between gap-2 w-full">
                          <Text
                            class="text-xs font-medium flex-1"
                            style={{ color: theme().foreground }}
                          >
                            {item().slug}
                          </Text>
                          <Text
                            class="text-xs shrink-0"
                            style={{ color: kindColor(item().kind) }}
                          >
                            {`[${item().kind}] ${formatDate(item().updated)}`}
                          </Text>
                        </View>
                        <Text class="text-xs w-full" style={{ color: theme().muted }}>
                          {item().line}
                        </Text>
                      </Button>

                      <If when={isOpen()}>
                        <View
                          class="flex-col gap-1.5 pt-1.5 border-t"
                          style={{ borderColor: theme().border }}
                        >
                          <If when={item().body.length > 0}>
                            <Text class="text-xs" style={{ color: theme().foreground }}>
                              {item().body}
                            </Text>
                          </If>
                          <If when={Boolean(item().source)}>
                            <Text class="text-xs" style={{ color: theme().dim }}>
                              {`source: ${item().source?.conversationId ?? ""}${
                                item().source?.messageId ? `#${item().source?.messageId}` : ""
                              }${item().source?.note ? ` (${item().source?.note})` : ""}`}
                            </Text>
                          </If>
                          <View class="flex-row items-center gap-1.5 pt-1">
                            <Button
                              testID={`memory-edit-${item().slug}`}
                              class="px-2 py-0.5 rounded-md"
                              style={{
                                backgroundColor: theme().surface,
                                borderColor: theme().border,
                                color: theme().foreground,
                              }}
                              hoverStyle={{ backgroundColor: theme().hover }}
                              onPress={() => openEditForm(item())}
                            >
                              <Text class="text-xs" style={{ color: theme().foreground }}>
                                Edit
                              </Text>
                            </Button>
                            <Button
                              testID={`memory-delete-${item().slug}`}
                              class="px-2 py-0.5 rounded-md"
                              style={{ backgroundColor: "transparent", color: theme().muted }}
                              hoverStyle={{ backgroundColor: theme().hover }}
                              disabled={busy()}
                              onPress={() => void deleteEntry(item().slug)}
                            >
                              <Text class="text-xs" style={{ color: theme().blocked }}>
                                Delete
                              </Text>
                            </Button>
                          </View>
                        </View>
                      </If>
                    </View>
                  );
                }}
              </Each>
            </If>
          </If>

          <If when={viewMode() === "candidate"}>
            <If
              when={hasCandidate()}
              else={
                <View
                  testID="memory-candidate-empty"
                  class="rounded-lg border p-3 flex-col gap-1"
                  style={{
                    backgroundColor: theme().surface,
                    borderColor: theme().border,
                  }}
                >
                  <Text class="text-xs font-medium" style={{ color: theme().foreground }}>
                    暂无待审阅的整理候选
                  </Text>
                  <Text class="text-xs" style={{ color: theme().muted }}>
                    {`通过 \`ewe memory candidate save --scope ${selectedScope()} ...\` 生成重写候选后，可在此对比 diff 并确认应用或丢弃。`}
                  </Text>
                </View>
              }
            >
              <View testID="memory-candidate-review" class="flex-col gap-2">
                <View
                  class="rounded-lg border p-2.5 flex-col gap-1.5"
                  style={{
                    backgroundColor: theme().surface,
                    borderColor: theme().border,
                  }}
                >
                  <Text class="text-xs font-medium" style={{ color: theme().foreground }}>
                    {candidateDiff()?.summary || "Dreaming 候选整理"}
                  </Text>
                  <If when={Boolean(candidateDiff()?.instructions)}>
                    <Text class="text-xs" style={{ color: theme().dim }}>
                      {`Focus: ${candidateDiff()?.instructions ?? ""}`}
                    </Text>
                  </If>
                  <Text class="text-xs" style={{ color: theme().muted }}>
                    {`+${candidateDiff()?.added.length ?? 0} added · ~${candidateDiff()?.updated.length ?? 0} updated · -${candidateDiff()?.removed.length ?? 0} removed · ${candidateDiff()?.unchangedCount ?? 0} unchanged (${candidateDiff()?.currentCount ?? 0} → ${candidateDiff()?.candidateCount ?? 0})`}
                  </Text>
                  <View class="flex-row items-center gap-1.5 pt-1">
                    <Button
                      testID="memory-candidate-apply"
                      class="px-2.5 py-1 rounded-md"
                      style={{
                        backgroundColor: theme().accent,
                        color: theme().accent_foreground,
                      }}
                      hoverStyle={{ opacity: 0.9 }}
                      disabled={busy()}
                      onPress={() => void applyCandidate()}
                    >
                      <Text
                        class="text-xs font-medium"
                        style={{ color: theme().accent_foreground }}
                      >
                        {busy() ? "Applying..." : "Apply Candidate"}
                      </Text>
                    </Button>
                    <Button
                      testID="memory-candidate-discard"
                      class="px-2.5 py-1 rounded-md"
                      style={{ backgroundColor: "transparent", color: theme().muted }}
                      hoverStyle={{ backgroundColor: theme().hover }}
                      disabled={busy()}
                      onPress={() => void discardCandidate()}
                    >
                      <Text class="text-xs" style={{ color: theme().blocked }}>
                        Discard
                      </Text>
                    </Button>
                  </View>
                </View>

                <Each of={candidateDiff()?.added ?? []} key={(e) => `add-${e.slug}`}>
                  {(item) => (
                    <View
                      class="rounded-lg border p-2 flex-col gap-0.5"
                      style={{
                        backgroundColor: theme().surface,
                        borderColor: theme().done,
                      }}
                    >
                      <Text class="text-xs font-medium" style={{ color: theme().done }}>
                        {`+ ${item().slug} [${item().kind}]`}
                      </Text>
                      <Text class="text-xs" style={{ color: theme().foreground }}>
                        {item().line}
                      </Text>
                    </View>
                  )}
                </Each>

                <Each of={candidateDiff()?.updated ?? []} key={(p) => `upd-${p.slug}`}>
                  {(pair) => (
                    <View
                      class="rounded-lg border p-2 flex-col gap-1"
                      style={{
                        backgroundColor: theme().surface,
                        borderColor: theme().working,
                      }}
                    >
                      <Text class="text-xs font-medium" style={{ color: theme().working }}>
                        {`~ ${pair().slug} [${pair().after.kind}]`}
                      </Text>
                      <Text class="text-xs" style={{ color: theme().dim }}>
                        {`- ${pair().before.line}`}
                      </Text>
                      <Text class="text-xs" style={{ color: theme().foreground }}>
                        {`+ ${pair().after.line}`}
                      </Text>
                    </View>
                  )}
                </Each>

                <Each of={candidateDiff()?.removed ?? []} key={(e) => `rem-${e.slug}`}>
                  {(item) => (
                    <View
                      class="rounded-lg border p-2 flex-col gap-0.5"
                      style={{
                        backgroundColor: theme().surface,
                        borderColor: theme().blocked,
                      }}
                    >
                      <Text class="text-xs font-medium" style={{ color: theme().blocked }}>
                        {`- ${item().slug} [${item().kind}]`}
                      </Text>
                      <Text class="text-xs" style={{ color: theme().dim }}>
                        {item().line}
                      </Text>
                    </View>
                  )}
                </Each>
              </View>
            </If>
          </If>
        </View>
      </Scroll>
    </View>
  );
}
