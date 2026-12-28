import { keymap, signal, Text } from "nsh";
import { onCleanup, theme } from "ewe";
import { Button, effect, Icon, Image, Input, Select, View } from "ewe/ui";
import { FolderPicker } from "./folder-picker";
import { ModelFamilyPicker } from "./model-picker";
import {
  filterSlashCommands,
  groupLabelForCommand,
  parseSlashTrigger,
  SlashMenu,
  type SlashArgCandidate,
  type SlashMenuEntry,
} from "./slash-menu";
import {
  toBase64,
  MAX_PENDING_ATTACHMENTS,
  MAX_ATTACHMENT_BYTES,
  MAX_TOTAL_ATTACHMENT_BYTES,
  type ConversationStore,
  type PastedJsFile,
} from "./store";
import { withAlpha } from "./types";

const pixelEwe = `data:image/svg+xml,${encodeURIComponent(
  '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 18 12" width="36" height="24"><path fill="white" fill-rule="evenodd" d="M4 0h9v2h2v1h3v2h-3v4h-2v3h-2V9H7v3H5V9H3V5H0V3h3V2h1zM5 3v2h1V3zm7 0v2h1V3zM8 6v1h2V6z"/></svg>',
)}`;

export interface ComposerProps {
  store: ConversationStore;
  docked: boolean;
  studio?: boolean;
}

export function Composer(props: ComposerProps) {
  const colors = theme();
  const s = props.store;
  const envOpen = signal(false);
  const slashActiveIdx = signal(0);
  const slashDismissedFor = signal<string | null>(null);

  const slashTrigger = () => {
    const text = s.draft();
    if (slashDismissedFor() !== null && slashDismissedFor() === text) return null;
    return parseSlashTrigger(text);
  };

  const slashMenuEntries = (): SlashMenuEntry[] => {
    const trig = slashTrigger();
    if (!trig) return [];
    if (trig.mode === "command") {
      const filtered = filterSlashCommands(s.slashCommands(), trig.query);
      return filtered.map((item) => ({
        kind: "command" as const,
        id: item.id,
        group: groupLabelForCommand(item),
        item,
      }));
    }

    const q = trig.query.trim().toLowerCase();
    const entries: SlashMenuEntry[] = [];
    if (trig.command === "model") {
      for (const fam of s.visibleModelFamilies()) {
        const hay = `${fam.familyId} ${fam.name} ${fam.resolvedModelName || ""}`.toLowerCase();
        if (q && !hay.includes(q)) continue;
        const arg: SlashArgCandidate = {
          id: `family-${fam.familyId}`,
          value: `family:${fam.familyId}`,
          label: fam.name || fam.familyId,
          description: fam.resolvedModelName || fam.description || undefined,
          badge: "Family",
        };
        entries.push({ kind: "arg", id: arg.id, group: "Model Families", command: "model", arg });
      }
      for (const mod of s.availableModels()) {
        const hay = `${mod.model_id} ${mod.name} ${mod.description || ""}`.toLowerCase();
        if (q && !hay.includes(q)) continue;
        const arg: SlashArgCandidate = {
          id: `model-${mod.model_id}`,
          value: `model:${mod.model_id}`,
          label: mod.name || mod.model_id,
          description: mod.model_id !== mod.name ? mod.model_id : mod.description || undefined,
          badge: "Model",
        };
        entries.push({ kind: "arg", id: arg.id, group: "Models", command: "model", arg });
      }
    } else if (trig.command === "effort") {
      const items: SlashArgCandidate[] = [
        { id: "effort-default", value: "default", label: "default", description: "Use profile default" },
        ...s.availableEfforts().map((e) => ({
          id: `effort-${e.value}`,
          value: e.value,
          label: e.name || e.value,
          description: e.description || undefined,
        })),
      ];
      for (const arg of items) {
        if (q && !`${arg.value} ${arg.label}`.toLowerCase().includes(q)) continue;
        entries.push({ kind: "arg", id: arg.id, group: "Reasoning Effort", command: "effort", arg });
      }
    } else if (trig.command === "bot") {
      const items: SlashArgCandidate[] = [
        { id: "bot-none", value: "none", label: "No bot", description: "Clear active @bot" },
        ...s.bots().map((b) => ({
          id: `bot-${b.tag}`,
          value: b.tag,
          label: `@${b.tag}`,
          description: b.description || (b.name !== b.tag ? b.name : undefined),
        })),
      ];
      for (const arg of items) {
        if (q && !`${arg.value} ${arg.label} ${arg.description || ""}`.toLowerCase().includes(q)) {
          continue;
        }
        entries.push({ kind: "arg", id: arg.id, group: "Bots", command: "bot", arg });
      }
    }
    return entries;
  };

  const clampedSlashIdx = () => {
    const len = slashMenuEntries().length;
    if (len === 0) return 0;
    const raw = slashActiveIdx();
    return raw < 0 ? 0 : raw >= len ? len - 1 : raw;
  };

  const handleDraftChange = (next: string) => {
    slashDismissedFor.set(null);
    slashActiveIdx.set(0);
    s.setDraftText(next);
  };

  const handleSelectSlashEntry = async (entry: SlashMenuEntry) => {
    const trig = slashTrigger();
    const prefix = trig?.prefix ?? "";
    slashDismissedFor.set(null);
    slashActiveIdx.set(0);
    if (entry.kind === "arg") {
      s.setDraftText(prefix, true);
      await s.executeBuiltinCommand(entry.command, entry.arg.value);
      return;
    }
    await s.applySlashCommandSelection(entry.item, prefix);
  };

  const handleInputSubmit = async () => {
    const entries = slashMenuEntries();
    if (entries.length > 0) {
      const selected = entries[clampedSlashIdx()];
      if (selected) {
        await handleSelectSlashEntry(selected);
        return;
      }
    }
    await s.submitMessage();
  };

  const machineOptions = () =>
    s.machines().map((m) => ({
      value: m.is_local ? "" : m.machine_id,
      title: m.is_local && !(props.docked && props.studio) ? "Local" : m.name || m.machine_id,
    }));

  const agentOptions = () => [
    { value: "", title: "Auto agent" },
    ...s.agentProfiles().map((p) => {
      const label = p.display_name || p.profile_id;
      const suffix = !p.available
        ? " (unavailable)"
        : p.auth_status === "missing_credentials"
          ? " (needs auth)"
          : "";
      return {
        value: p.profile_id,
        title: `${label}${suffix}`,
      };
    }),
  ];

  const botOptions = () => [
    { value: "", title: "No bot" },
    ...s.bots().map((b) => ({
      value: b.tag,
      title:
        b.name && b.name.toLowerCase() !== b.tag.toLowerCase()
          ? `@${b.tag} · ${b.name}`
          : `@${b.tag}`,
    })),
  ];

  const mentionCandidates = () => {
    const match = s.draft().match(/^@([a-zA-Z0-9_-]*)$/);
    if (!match) return [];
    const query = match[1].toLowerCase();
    return s.bots().filter(
      (b) =>
        b.tag.toLowerCase().includes(query) ||
        b.name.toLowerCase().includes(query),
    );
  };

  const applyBotMention = (tag: string) => {
    s.setDraftText(`@${tag} `);
  };

  const folderOptions = () => [
    { value: "", title: "Choose folder" },
    ...s.projects().map((p) => ({
      value: `project:${p.id}`,
      title: p.workspace_path ? `${p.name} (${p.workspace_path})` : p.name,
      group: "Projects",
    })),
    ...s.localDirs().map((d) => ({
      value: `dir:${d.path}`,
      title: d.name,
      group: "Folders",
    })),
  ];

  const currentFolderValue = () => {
    if (s.selectedProjectId()) return `project:${s.selectedProjectId()}`;
    if (s.selectedCwd()) return `dir:${s.selectedCwd()}`;
    return "";
  };

  const prependSlash = () => {
    const cur = s.draft();
    slashDismissedFor.set(null);
    slashActiveIdx.set(0);
    if (cur.trim() === "/") {
      s.setDraftText("");
    } else if (!cur.startsWith("/")) {
      s.setDraftText(`/${cur}`);
    }
    void s.loadSlashCommands();
  };

  /** Claude Desktop 风格激活态 Skill & Command 徽章芯片区（三个变体共用）。 */
  const renderActiveCommandChips = () => (
    <If when={s.activeSkills().length > 0 || Boolean(s.activeCommand())}>
      <View
        testID="conversation-composer-active-chips"
        class="flex-row flex-wrap items-center gap-1.5"
      >
        <If when={Boolean(s.activeCommand())}>
          <View
            testID="conversation-composer-command-chip"
            class="flex-row items-center gap-1.5 rounded-lg border px-2 py-0.5"
            style={{
              backgroundColor: withAlpha(colors.accent, 0.1),
              borderColor: withAlpha(colors.accent, 0.38),
            }}
          >
            <Icon name="terminal" size={12} color={colors.accent} />
            <Text class="font-mono" style={{ color: colors.accent, fontSize: 11.5 }}>
              {`/${s.activeCommand()?.name || ""}`}
            </Text>
            <Button
              variant="icon"
              testID="conversation-composer-command-chip-remove"
              onPress={s.clearActiveCommand}
            >
              <Icon name="close" size={11} color={colors.muted} />
            </Button>
          </View>
        </If>
        <Each of={s.activeSkills()} key={(sk) => sk.name}>
          {(sk) => (
            <View
              testID={`conversation-composer-skill-chip-${sk().name}`}
              class="flex-row items-center gap-1.5 rounded-lg border px-2 py-0.5"
              style={{
                backgroundColor: withAlpha(colors.accent, 0.12),
                borderColor: withAlpha(colors.accent, 0.4),
              }}
            >
              <Icon name="spark" size={12} color={colors.accent} />
              <Text class="font-mono" style={{ color: colors.accent, fontSize: 11.5 }}>
                {`/${sk().name}`}
              </Text>
              <Button
                variant="icon"
                testID={`conversation-composer-skill-remove-${sk().name}`}
                onPress={() => s.removeSkill(sk().name)}
              >
                <Icon name="close" size={11} color={colors.muted} />
              </Button>
            </View>
          )}
        </Each>
      </View>
    </If>
  );

  const attachmentChipLabel = (name: string, size: number) => {
    const kb = Math.max(1, Math.round(size / 1024));
    const short = name.length > 24 ? `${name.slice(0, 21)}…` : name;
    return `${short} · ${kb}KB`;
  };

  /** 待发附件芯片区（Studio / Docked / 空态三个变体共用）。 */
  const renderAttachments = () => (
    <If when={s.pendingAttachments().length > 0}>
      <View
        testID="conversation-composer-attachments"
        class="flex-row flex-wrap gap-1.5"
      >
        <Each of={s.pendingAttachments()} key={(a) => a.id}>
          {(att) => (
            <View
              testID={`conversation-composer-attachment-chip-${att().id}`}
              class="flex-row items-center gap-1.5 rounded-lg border px-2 py-1"
              style={{
                backgroundColor: colors.surface,
                borderColor: colors.border,
              }}
            >
              <Icon name="fileText" size={13} color={colors.accent} />
              <Text style={{ color: colors.foreground, fontSize: 11 }}>
                {attachmentChipLabel(att().name, att().size)}
              </Text>
              <Button
                variant="icon"
                testID={`conversation-composer-attachment-remove-${att().id}`}
                onPress={() => s.removeAttachment(att().id)}
              >
                <Icon name="close" size={12} color={colors.muted} />
              </Button>
            </View>
          )}
        </Each>
      </View>
    </If>
  );

  /** 粘贴 / 发送反馈临时提示条（三个变体共用，可手动关闭）。 */
  const renderPasteNotice = () => (
    <If when={Boolean(s.pasteNotice())}>
      <View
        testID="conversation-paste-notice"
        class="flex-row items-center gap-1.5 rounded-lg border px-2.5 py-1.5"
        style={{
          backgroundColor: colors.surface,
          borderColor: colors.blocked,
        }}
      >
        <Icon name="alertCircle" size={13} color={colors.blocked} />
        <Text
          class="flex-1 text-xs"
          style={{ color: colors.foreground, numberOfLines: 2 }}
        >
          {s.pasteNotice() || ""}
        </Text>
        <Button
          variant="icon"
          testID="conversation-paste-notice-dismiss"
          onPress={s.clearPasteNotice}
        >
          <Icon name="close" size={12} color={colors.muted} />
        </Button>
      </View>
    </If>
  );

  const isAuto = () => s.permissionMode() === "auto";
  const hasDraft = () => s.draft().trim().length > 0;
  const canSubmit = () =>
    hasDraft() ||
    s.pendingAttachments().length > 0 ||
    s.activeSkills().length > 0 ||
    Boolean(s.activeCommand());

  /** 把 `onPaste` 事件里的 File 转为 base64 附件并交给 store；被拒文件合并为一条提示。 */
  const handlePaste = (e?: {
    files?: PastedJsFile[];
    tooLarge?: { name?: string; type?: string; size?: number }[];
  }) => {
    const oversizeNames = (e?.tooLarge ?? []).map((f) => f.name || "图片");
    const files = e?.files ?? [];
    // 异步读取期间可能切换会话：读完后若已不在原会话，直接丢弃附件与提示，避免串会话。
    const originConvId = s.conversationId();
    const nonImage: string[] = [];
    // 各类被拒文件的归并状态，统一在全部读取 settle 后汇总成一条提示，避免闪烁覆盖。
    let readFailed = 0;
    let limitHit = false;
    let pendingReads = 0;
    let reported = false;
    // tooLarge（nsh 原生判定超限）与 store 层拒收的超限文件合并去重后统一输出一次。
    const allOversize = [...oversizeNames];
    const allTotalOversize: string[] = [];

    const reportNotice = () => {
      if (reported) return;
      reported = true;
      if (s.conversationId() !== originConvId) return;
      const parts: string[] = [];
      if (allOversize.length > 0) {
        const shown = allOversize.slice(0, 3).join("、");
        parts.push(`已跳过超过 10MB 的文件：${shown}${allOversize.length > 3 ? " 等" : ""}`);
      }
      if (allTotalOversize.length > 0) {
        const shown = allTotalOversize.slice(0, 3).join("、");
        parts.push(
          `单条消息附件总大小不能超过 20MB，已跳过：${shown}${allTotalOversize.length > 3 ? " 等" : ""}`,
        );
      }
      if (nonImage.length > 0) {
        const shown = nonImage.slice(0, 3).join("、");
        parts.push(`仅支持粘贴图片，已跳过：${shown}${nonImage.length > 3 ? " 等" : ""}`);
      }
      if (readFailed > 0) {
        parts.push(
          readFailed === 1 ? "有 1 个文件读取失败，已跳过" : `${readFailed} 个文件读取失败，已跳过`,
        );
      }
      if (limitHit) {
        parts.push(`单条消息最多附加 ${MAX_PENDING_ATTACHMENTS} 张图片，已跳过其余文件`);
      }
      if (parts.length > 0) {
        s.showPasteNotice(parts.join("；"));
      }
    };
    const finishIfDone = () => {
      if (pendingReads === 0) reportNotice();
    };

    for (const file of files) {
      const mime = file.type || "";
      if (!mime.startsWith("image/")) {
        nonImage.push(file.name || "文件");
        continue;
      }
      if (typeof file.arrayBuffer !== "function") {
        readFailed += 1;
        continue;
      }
      pendingReads += 1;
      // 捕获读取失败与空文件，避免 unhandled rejection。
      Promise.resolve()
        .then(() => Promise.resolve(file.arrayBuffer!()))
        .then((buf: ArrayBuffer) => {
          if (s.conversationId() !== originConvId) return;
          const bytes = new Uint8Array(buf);
          if (bytes.length === 0) {
            readFailed += 1;
            return;
          }
          // 超大或已达上限时提前短路，不做无谓的 toBase64 编码。
          if (bytes.length > MAX_ATTACHMENT_BYTES) {
            const name = file.name || "图片";
            if (!allOversize.includes(name)) allOversize.push(name);
            return;
          }
          const currentAtts = s.pendingAttachments();
          if (currentAtts.length >= MAX_PENDING_ATTACHMENTS) {
            limitHit = true;
            return;
          }
          const currentTotalBytes = currentAtts.reduce((sum, item) => sum + item.size, 0);
          if (currentTotalBytes + bytes.length > MAX_TOTAL_ATTACHMENT_BYTES) {
            const name = file.name || "图片";
            if (!allTotalOversize.includes(name)) allTotalOversize.push(name);
            return;
          }
          const result = s.addPastedFiles([
            {
              name: file.name || "pasted-image.png",
              mimeType: mime,
              size: bytes.length,
              data: toBase64(bytes),
            },
          ]);
          if (result.rejectedLimit > 0) limitHit = true;
          for (const name of result.rejectedOversize) {
            if (!allOversize.includes(name)) allOversize.push(name);
          }
          for (const name of result.rejectedTotalOversize) {
            if (!allTotalOversize.includes(name)) allTotalOversize.push(name);
          }
        })
        .catch(() => {
          readFailed += 1;
        })
        .then(() => {
          pendingReads -= 1;
          finishIfDone();
        });
    }
    finishIfDone();
  };

  const folderLabel = () => {
    const project = s.projects().find((p) => p.id === s.selectedProjectId());
    return project?.name || s.selectedCwd()?.split(/[\\/]/).filter(Boolean).pop() || "Choose folder";
  };

  const envSummaryLabel = () => {
    const parts: string[] = [];
    if (s.selectedBotTag()) parts.push(`@${s.selectedBotTag()}`);
    if (currentFolderValue()) parts.push(folderLabel());
    return parts.length > 0 ? parts.join(" · ") : "env";
  };

  const bindKeySafe = (
    chord: string,
    handler: () => void,
    opts: { when: string; overFocused?: boolean; passThrough?: boolean },
  ): (() => void) | null => {
    try {
      const off = keymap.bind(chord, handler, opts as any);
      return typeof off === "function" ? off : null;
    } catch {
      return null;
    }
  };

  const offCtrlEnter = bindKeySafe(
    "ctrl+enter",
    () => {
      if (canSubmit()) void s.queueMessage();
    },
    { when: "always", overFocused: true },
  );

  // 仅在斜杠补全浮层打开时动态绑定方向键 / Tab / Esc，避免影响多行输入和全局 Esc 关闭搜索/弹层。
  let activeMenuUnbinds: Array<() => void> = [];
  const clearMenuKeybinds = () => {
    for (const off of activeMenuUnbinds) {
      try {
        off();
      } catch {}
    }
    activeMenuUnbinds = [];
  };
  effect(() => {
    const isOpen = slashMenuEntries().length > 0;
    clearMenuKeybinds();
    if (!isOpen) return;
    const binds = [
      bindKeySafe(
        "down",
        () => {
          const len = slashMenuEntries().length;
          if (len === 0) return;
          slashActiveIdx.set((clampedSlashIdx() + 1) % len);
        },
        { when: "always", overFocused: true, passThrough: true },
      ),
      bindKeySafe(
        "up",
        () => {
          const len = slashMenuEntries().length;
          if (len === 0) return;
          slashActiveIdx.set((clampedSlashIdx() - 1 + len) % len);
        },
        { when: "always", overFocused: true, passThrough: true },
      ),
      bindKeySafe(
        "tab",
        () => {
          const entries = slashMenuEntries();
          if (entries.length === 0) return;
          const selected = entries[clampedSlashIdx()];
          if (selected) void handleSelectSlashEntry(selected);
        },
        { when: "always", overFocused: true, passThrough: true },
      ),
      bindKeySafe(
        "escape",
        () => {
          if (slashMenuEntries().length > 0) {
            slashDismissedFor.set(s.draft());
          }
        },
        { when: "always", overFocused: true, passThrough: true },
      ),
    ];
    activeMenuUnbinds = binds.filter((fn): fn is () => void => Boolean(fn));
  });
  onCleanup(() => {
    clearMenuKeybinds();
    if (offCtrlEnter) {
      try {
        offCtrlEnter();
      } catch {}
    }
  });

  return (
    <View class="flex-col w-full gap-1.5">
      <If when={s.queuedMessages().length > 0}>
        <View
          class="flex-col w-full rounded-xl border px-3 py-2 gap-1.5"
          style={{
            backgroundColor: colors.surface,
            borderColor: colors.border,
          }}
        >
          <Each of={s.queuedMessages()} key={(q) => q.id}>
            {(item) => (
              <View class="w-full flex-row items-center justify-between gap-2">
                <Text
                  class="flex-1 text-xs"
                  style={{ color: colors.foreground, numberOfLines: 1 }}
                >
                  {item().attachments.length > 0
                    ? `[${item().attachments.length} 张图片]${item().text ? ` ${item().text}` : ""}`
                    : item().text}
                </Text>
                <View class="flex-row items-center gap-1">
                  <Button
                    variant="surface"
                    class="px-2 py-0.5 rounded-md border flex-row items-center justify-center"
                    onPress={() => s.sendQueuedNow(item().id)}
                  >
                    <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
                      Send now
                    </Text>
                  </Button>
                  <Button
                    variant="icon"
                    onPress={() => s.removeQueued(item().id)}
                  >
                    <Icon name="close" size={13} color={colors.muted} />
                  </Button>
                </View>
              </View>
            )}
          </Each>
        </View>
      </If>

      <SlashMenu
        entries={slashMenuEntries}
        activeIndex={clampedSlashIdx}
        untrustedWorkspaceSkills={s.untrustedWorkspaceSkills}
        onSelect={(entry) => void handleSelectSlashEntry(entry)}
        onDismiss={() => slashDismissedFor.set(s.draft())}
      />

      <If when={mentionCandidates().length > 0 && slashMenuEntries().length === 0}>
        <View
          testID="conversation-bot-mention-list"
          class="flex-col w-full rounded-xl border p-1.5 gap-1"
          style={{
            backgroundColor: colors.popover,
            borderColor: colors.border,
          }}
        >
          <Each of={mentionCandidates()} key={(b) => b.id}>
            {(bot) => (
              <Button
                variant="ghost"
                testID={`conversation-bot-mention-${bot().tag}`}
                class="w-full px-2.5 py-1.5 rounded-lg flex-row items-center justify-between gap-2"
                onPress={() => applyBotMention(bot().tag)}
              >
                <View class="flex-row items-center gap-1.5">
                  <Text class="text-xs font-medium" style={{ color: colors.accent }}>
                    {`@${bot().tag}`}
                  </Text>
                  <If when={Boolean(bot().name) && bot().name.toLowerCase() !== bot().tag.toLowerCase()}>
                    <Text class="text-xs" style={{ color: colors.foreground }}>
                      {bot().name}
                    </Text>
                  </If>
                </View>
                <If when={Boolean(bot().description)}>
                  <Text
                    class="text-xs flex-1"
                    style={{ color: colors.muted, numberOfLines: 1, textAlign: "right" }}
                  >
                    {bot().description || ""}
                  </Text>
                </If>
              </Button>
            )}
          </Each>
        </View>
      </If>

      {props.studio && props.docked ? (
        <View class="flex-col w-full gap-1.5">
          <If when={envOpen()}>
            <View
              testID="studio-composer-env-bar"
              class="w-full rounded-lg border px-2.5 py-1.5 flex-row flex-wrap items-center gap-x-2.5 gap-y-1"
              style={{
                backgroundColor: colors.surface,
                borderColor: colors.border,
              }}
            >
              <View class="flex-row items-center gap-1">
                <Icon name="monitor" size={13} color={colors.dim} />
                <Select
                  items={machineOptions()}
                  value={s.selectedMachineId() ?? ""}
                  placeholder="This computer"
                  onChange={s.selectMachine}
                />
              </View>
              <View class="flex-row items-center gap-1">
                <Icon name="spark" size={13} color={colors.dim} />
                <Select
                  items={agentOptions()}
                  value={s.selectedProfileId() ?? ""}
                  placeholder="Auto agent"
                  onChange={s.selectProfile}
                />
              </View>
              <If when={s.bots().length > 0}>
                <View testID="conversation-bot-select-wrap" class="flex-row items-center gap-1">
                  <Icon
                    name="plugins"
                    size={13}
                    color={s.selectedBotTag() ? colors.accent : colors.dim}
                  />
                  <Select
                    testID="conversation-bot-select"
                    items={botOptions()}
                    value={s.selectedBotTag() ?? ""}
                    placeholder="@bot"
                    onChange={s.selectBot}
                  />
                </View>
              </If>
              <View class="flex-row items-center gap-1">
                <Icon name="folder" size={13} color={colors.dim} />
                <Select
                  items={folderOptions()}
                  value={currentFolderValue()}
                  placeholder="Choose folder"
                  searchable
                  onChange={s.selectFolder}
                />
              </View>
            </View>
          </If>

          <View
            testID="studio-composer-box"
            class="flex-col rounded-xl border px-3 pt-2.5 pb-2 gap-2"
            style={{
              backgroundColor: colors.surface,
              borderColor: colors.border,
            }}
          >
            {renderPasteNotice()}
            {renderActiveCommandChips()}
            {renderAttachments()}
            <Input
              testID="conversation-composer-input"
              multiline
              autoFocus
              submitBehavior="submit"
              value={s.draft()}
              placeholder={
                s.isRunning()
                  ? "Enter to steer · Ctrl+Enter to queue"
                  : s.activeSkills().length > 0 || s.activeCommand()
                    ? "Describe your task or arguments..."
                    : "Ask ewe to change something... (/ for skills & commands)"
              }
              onChangeText={handleDraftChange}
              onSubmit={handleInputSubmit}
              onPaste={handlePaste}
              pasteMaxSize={MAX_ATTACHMENT_BYTES}
              class="w-full text-sm py-0.5"
              style={{
                backgroundColor: "transparent",
                borderColor: "transparent",
                borderWidth: 0,
                color: colors.foreground,
              }}
            />

            <View class="flex-row items-center justify-between gap-2">
              <View class="flex-row flex-wrap items-center gap-2">
                <Button
                  variant="ghost"
                  testID="studio-composer-slash-toggle"
                  class="h-6 px-1.5 rounded-md flex-row items-center gap-1"
                  style={{
                    backgroundColor:
                      slashMenuEntries().length > 0 ? colors.raised : "transparent",
                  }}
                  onPress={prependSlash}
                >
                  <Icon
                    name="spark"
                    size={11}
                    color={
                      s.activeSkills().length > 0 || slashMenuEntries().length > 0
                        ? colors.accent
                        : colors.dim
                    }
                  />
                  <Text
                    class="font-mono"
                    style={{
                      fontSize: 11,
                      color:
                        s.activeSkills().length > 0 || slashMenuEntries().length > 0
                          ? colors.accent
                          : colors.dim,
                    }}
                  >
                    /
                  </Text>
                </Button>

                <ModelFamilyPicker store={s} compact />

                <Button
                  variant="ghost"
                  testID="studio-composer-env-toggle"
                  class="h-6 px-1.5 rounded-md flex-row items-center gap-1"
                  style={{
                    backgroundColor: envOpen() ? colors.raised : "transparent",
                  }}
                  onPress={() => envOpen.update((v) => !v)}
                >
                  <Icon
                    name="folder"
                    size={11}
                    color={s.selectedBotTag() || currentFolderValue() ? colors.accent : colors.dim}
                  />
                  <Text
                    class="font-mono"
                    style={{
                      fontSize: 11,
                      color:
                        s.selectedBotTag() || currentFolderValue()
                          ? colors.foreground
                          : colors.dim,
                    }}
                  >
                    {envSummaryLabel()}
                  </Text>
                </Button>

                <Button
                  variant="ghost"
                  testID="studio-composer-permission-toggle"
                  class="h-6 px-1.5 rounded-md flex-row items-center gap-1"
                  onPress={s.togglePermissionMode}
                >
                  <View
                    class="rounded-full"
                    style={{
                      width: 6,
                      height: 6,
                      backgroundColor: isAuto() ? colors.done : colors.accent,
                    }}
                  />
                  <Text
                    class="font-mono"
                    style={{
                      fontSize: 11,
                      color: isAuto() ? colors.done : colors.dim,
                    }}
                  >
                    {isAuto() ? "auto" : "manual"}
                  </Text>
                </Button>
              </View>

              <If
                when={s.isRunning()}
                else={
                  <Button
                    variant="accent"
                    testID="studio-composer-send"
                    class="w-7 h-7 rounded-full flex-row items-center justify-center"
                    style={{
                      backgroundColor: canSubmit() ? colors.solid : colors.raised,
                      opacity: canSubmit() ? 1 : 0.7,
                    }}
                    onPress={s.submitMessage}
                  >
                    <Icon
                      name="arrowUp"
                      size={14}
                      color={canSubmit() ? colors.solid_foreground : colors.dim}
                    />
                  </Button>
                }
              >
                <View class="flex-row items-center gap-1.5">
                  <If when={canSubmit()}>
                    <View class="flex-row items-center gap-1">
                      <Button
                        variant="surface"
                        class="h-6 px-2 rounded-md border flex-row items-center justify-center"
                        onPress={s.queueMessage}
                      >
                        <Text class="font-mono" style={{ fontSize: 11, color: colors.muted }}>
                          Queue
                        </Text>
                      </Button>
                      <Button
                        variant="accent"
                        class="h-6 px-2 rounded-md flex-row items-center justify-center"
                        onPress={s.submitMessage}
                      >
                        <Text
                          class="font-mono"
                          style={{ fontSize: 11, color: colors.accent_foreground }}
                        >
                          Steer
                        </Text>
                      </Button>
                    </View>
                  </If>
                  <Button
                    variant="surface"
                    class="w-7 h-7 rounded-full border flex-row items-center justify-center"
                    onPress={s.cancelTurn}
                  >
                    <Icon name="stop" size={11} color={colors.foreground} />
                  </Button>
                </View>
              </If>
            </View>
          </View>
        </View>
      ) : props.docked ? (
        <View
          class="flex-col rounded-xl border px-2.5 py-2 gap-2"
          style={{
            backgroundColor: colors.raised,
            borderColor: colors.border,
          }}
        >
          {renderPasteNotice()}
          {renderActiveCommandChips()}
          {renderAttachments()}
          <View class="flex-row items-center gap-2">
          <Button variant="icon" testID="docked-composer-slash-toggle" onPress={prependSlash}>
            <Icon
              name="plus"
              size={16}
              color={slashMenuEntries().length > 0 ? colors.accent : colors.muted}
            />
          </Button>
          <Input
            testID="conversation-composer-input"
            multiline
            autoFocus
            submitBehavior="submit"
            value={s.draft()}
            placeholder={
              s.isRunning()
                ? "Enter to steer · Ctrl+Enter to queue"
                : s.activeSkills().length > 0 || s.activeCommand()
                  ? "Describe your task or arguments..."
                  : "Type @ for bots · / for skills & commands"
            }
            onChangeText={handleDraftChange}
            onSubmit={handleInputSubmit}
            onPaste={handlePaste}
            pasteMaxSize={MAX_ATTACHMENT_BYTES}
            class="flex-1 text-sm py-0.5"
            style={{
              backgroundColor: "transparent",
              borderColor: "transparent",
              borderWidth: 0,
              color: colors.foreground,
            }}
          />
          <If
            when={s.isRunning()}
            else={
              <Button
                testID="conversation-composer-send"
                variant="accent"
                class="w-7 h-7 rounded-lg flex-row items-center justify-center"
                style={{ opacity: canSubmit() ? 1 : 0.45 }}
                onPress={s.submitMessage}
              >
                <Icon name="arrowUp" size={16} color={colors.accent_foreground} />
              </Button>
            }
          >
            <View class="flex-row items-center gap-1.5">
              <If when={canSubmit()}>
                <View class="flex-row items-center gap-1.5">
                  <Button
                    variant="surface"
                    class="h-7 px-2 rounded-lg border flex-row items-center justify-center"
                    onPress={s.queueMessage}
                  >
                    <Text class="text-xs font-medium" style={{ color: colors.muted }}>
                      Queue
                    </Text>
                  </Button>
                  <Button
                    variant="accent"
                    class="h-7 px-2 rounded-lg flex-row items-center justify-center"
                    onPress={s.submitMessage}
                  >
                    <Text class="text-xs font-medium" style={{ color: colors.accent_foreground }}>
                      Steer
                    </Text>
                  </Button>
                </View>
              </If>
              <Button
                variant="surface"
                class="w-7 h-7 rounded-lg border flex-row items-center justify-center"
                onPress={s.cancelTurn}
              >
                <Icon name="stop" size={12} color={colors.foreground} />
              </Button>
            </View>
          </If>
          </View>
        </View>
      ) : (
        <View
          class="relative flex-col rounded-2xl border px-3 pt-3 pb-2 gap-2"
          style={{
            backgroundColor: colors.background,
            borderColor: colors.border,
            boxShadow: "0 4px 20px rgba(0, 0, 0, 0.07)",
          }}
        >
          <Image
            src={pixelEwe}
            style={{
              position: "absolute",
              top: -25,
              right: 24,
              width: 36,
              height: 24,
              tintColor: colors.accent,
            }}
          />
          {renderPasteNotice()}
          {renderActiveCommandChips()}
          {renderAttachments()}
          <Input
            testID="conversation-composer-input"
            multiline
            autoFocus
            submitBehavior="submit"
            value={s.draft()}
            placeholder={
              s.activeSkills().length > 0 || s.activeCommand()
                ? "Describe your task or arguments..."
                : "Describe a task or ask a question"
            }
            onChangeText={handleDraftChange}
            onSubmit={handleInputSubmit}
            onPaste={handlePaste}
            pasteMaxSize={MAX_ATTACHMENT_BYTES}
            class="w-full text-sm min-h-11"
            style={{
              backgroundColor: "transparent",
              borderColor: "transparent",
              borderWidth: 0,
              color: colors.foreground,
            }}
          />
          <View class="flex-row items-center justify-between">
            <Button
              variant="icon"
              testID="empty-composer-slash-toggle"
              accessibilityLabel="Skills and commands"
              onPress={prependSlash}
            >
              <Icon
                name="plus"
                size={16}
                color={slashMenuEntries().length > 0 ? colors.accent : colors.muted}
              />
            </Button>
            <Button
              testID="conversation-composer-send"
              variant="icon"
              accessibilityLabel="Send message"
              disabled={!canSubmit()}
              onPress={s.submitMessage}
            >
              <Icon name="arrowUp" size={16} color={canSubmit() ? colors.foreground : colors.dim} />
            </Button>
          </View>
        </View>
      )}

      {!props.studio || !props.docked ? (
        <View class="flex-row flex-wrap items-center justify-between px-1 pt-0.5 gap-x-2 gap-y-1">
          <View class="flex-row flex-wrap items-center gap-x-2 gap-y-1">
            <FolderPicker store={s} />
            <View class="flex-row items-center gap-1">
              <Icon name="monitor" size={14} color={colors.muted} />
              <Select
                items={machineOptions()}
                value={s.selectedMachineId() ?? ""}
                placeholder="Local"
                onChange={s.selectMachine}
              />
            </View>
            <If when={!props.docked}>
              <Button
                variant="icon"
                testID="empty-composer-env-toggle"
                accessibilityLabel="Agent, bot and permissions"
                onPress={() => envOpen.update((open) => !open)}
              >
                <Icon name="sliders" size={14} color={isAuto() || envOpen() ? colors.accent : colors.muted} />
              </Button>
            </If>
            <If when={props.docked || envOpen() || Boolean(s.selectedProfileId())}>
              <View class="flex-row items-center gap-1">
                <Icon name="spark" size={14} color={colors.muted} />
                <Select
                  items={agentOptions()}
                  value={s.selectedProfileId() ?? ""}
                  placeholder="Auto agent"
                  onChange={s.selectProfile}
                />
              </View>
            </If>
            <If when={s.bots().length > 0 && (props.docked || envOpen() || Boolean(s.selectedBotTag()))}>
              <View testID="conversation-bot-select-wrap" class="flex-row items-center gap-1">
                <Icon
                  name="plugins"
                  size={14}
                  color={s.selectedBotTag() ? colors.accent : colors.muted}
                />
                <Select
                  testID="conversation-bot-select"
                  items={botOptions()}
                  value={s.selectedBotTag() ?? ""}
                  placeholder="@bot"
                  onChange={s.selectBot}
                />
              </View>
            </If>
          </View>
          <View class="flex-row items-center gap-2.5">
            <ModelFamilyPicker store={s} />
            {props.docked || envOpen() || isAuto() ? (
              <Button
                variant="ghost"
                class="px-1.5 py-0.5 rounded-md flex-row items-center gap-1.5"
                onPress={s.togglePermissionMode}
              >
                <View
                  class="w-7 h-4 rounded-full flex-row items-center px-0.5"
                  style={{
                    backgroundColor: isAuto() ? colors.done : colors.input,
                    justifyContent: isAuto() ? "flex-end" : "flex-start",
                  }}
                >
                  <View
                    class="w-3 h-3 rounded-full"
                    style={{ backgroundColor: isAuto() ? colors.accent_foreground : colors.muted }}
                  />
                </View>
                <Text
                  class="text-xs font-medium"
                  style={{ color: isAuto() ? colors.done : colors.accent }}
                >
                  {isAuto() ? "Auto" : "Manual"}
                </Text>
              </Button>
            ) : null}
          </View>
        </View>
      ) : null}
    </View>
  );
}
