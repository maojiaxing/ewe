import { keymap, signal, Text } from "nsh";
import { theme } from "ewe";
import { Button, Icon, Input, Select, View } from "ewe/ui";
import {
  toBase64,
  MAX_PENDING_ATTACHMENTS,
  MAX_ATTACHMENT_BYTES,
  type ConversationStore,
  type PastedJsFile,
} from "./store";

export interface ComposerProps {
  store: ConversationStore;
  docked: boolean;
  studio?: boolean;
}

export function Composer(props: ComposerProps) {
  const colors = theme();
  const s = props.store;
  const envOpen = signal(false);

  const machineOptions = () =>
    s.machines().map((m) => ({
      value: m.is_local ? "" : m.machine_id,
      title: m.name || m.machine_id,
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

  const modelAndEffortOptions = () => {
    const models = s.availableModels();
    const efforts = s.availableEfforts();
    const curModel = s.selectedModel() ?? "";
    const curEffort = s.selectedEffort() ?? "";

    const modelItems = [
      {
        value: "model:",
        title: `${curModel === "" ? "✓ " : ""}Default model`,
        group: "Models",
      },
      ...models.map((m) => ({
        value: `model:${m.model_id}`,
        title: `${curModel === m.model_id ? "✓ " : ""}${m.name || m.model_id}`,
        group: "Models",
      })),
    ];
    if (curModel && !models.some((m) => m.model_id === curModel)) {
      modelItems.push({
        value: `model:${curModel}`,
        title: `✓ ${curModel}`,
        group: "Models",
      });
    }

    if (efforts.length === 0) return modelItems;

    const effortItems = efforts.map((e) => ({
      value: `effort:${e.value}`,
      title: `${curEffort === e.value ? "✓ " : ""}${e.name || e.value}`,
      group: "Effort",
    }));

    return [...modelItems, ...effortItems];
  };

  const modelAndEffortLabel = () => {
    const curModel = s.selectedModel();
    const matchedModel = s.availableModels().find((m) => m.model_id === curModel);
    const modelName = curModel ? matchedModel?.name || curModel : "Default model";
    const curEffort = s.selectedEffort();
    const matchedEffort = s.availableEfforts().find((e) => e.value === curEffort);
    const effortName = curEffort ? matchedEffort?.name || curEffort : "";
    return effortName ? `${modelName} · ${effortName}` : modelName;
  };

  const prependSlash = () => {
    const cur = s.draft();
    if (!cur.startsWith("/")) s.setDraftText(`/${cur}`);
  };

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
  const canSubmit = () => hasDraft() || s.pendingAttachments().length > 0;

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

    const reportNotice = () => {
      if (reported) return;
      reported = true;
      if (s.conversationId() !== originConvId) return;
      const parts: string[] = [];
      if (allOversize.length > 0) {
        const shown = allOversize.slice(0, 3).join("、");
        parts.push(`已跳过超过 10MB 的文件：${shown}${allOversize.length > 3 ? " 等" : ""}`);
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
          if (s.pendingAttachments().length >= MAX_PENDING_ATTACHMENTS) {
            limitHit = true;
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

  const modelOnlyOptions = () => {
    const models = s.availableModels();
    const curModel = s.selectedModel() ?? "";
    const items = [
      { value: "model:", title: `${curModel === "" ? "✓ " : ""}Default model` },
      ...models.map((m) => ({
        value: `model:${m.model_id}`,
        title: `${curModel === m.model_id ? "✓ " : ""}${m.name || m.model_id}`,
      })),
    ];
    if (curModel && !models.some((m) => m.model_id === curModel)) {
      items.push({ value: `model:${curModel}`, title: `✓ ${curModel}` });
    }
    return items;
  };

  const effortOnlyOptions = () =>
    s.availableEfforts().map((e) => ({
      value: `effort:${e.value}`,
      title: `${s.selectedEffort() === e.value ? "✓ " : ""}${e.name || e.value}`,
    }));

  const modelOnlyLabel = () => {
    const curModel = s.selectedModel();
    const matched = s.availableModels().find((m) => m.model_id === curModel);
    return curModel ? matched?.name || curModel : "Default model";
  };

  const effortOnlyLabel = () => {
    const curEffort = s.selectedEffort();
    const matched = s.availableEfforts().find((e) => e.value === curEffort);
    return curEffort ? matched?.name || curEffort : "effort";
  };

  const envSummaryLabel = () => {
    const parts: string[] = [];
    if (s.selectedBotTag()) parts.push(`@${s.selectedBotTag()}`);
    const proj = s.projects().find((p) => p.id === s.selectedProjectId());
    if (proj) parts.push(proj.name);
    else if (s.selectedCwd()) {
      const segs = s.selectedCwd()!.split(/[\\/]/).filter(Boolean);
      if (segs.length > 0) parts.push(segs[segs.length - 1]);
    }
    return parts.length > 0 ? parts.join(" · ") : "env";
  };

  keymap.bind(
    "ctrl+enter",
    () => {
      if (canSubmit()) void s.queueMessage();
    },
    { when: "always", overFocused: true },
  );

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

      <If when={mentionCandidates().length > 0}>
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

      {props.studio ? (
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
                  : "Ask ewe to change something..."
              }
              onChangeText={(t: string) => s.setDraftText(t)}
              onSubmit={s.submitMessage}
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
                <Select
                  items={modelOnlyOptions()}
                  value={`model:${s.selectedModel() ?? ""}`}
                  onChange={s.selectModelOrEffort}
                  trigger={
                    <View class="flex-row items-center gap-1 px-1.5 py-0.5 rounded-md">
                      <Icon name="cpu" size={12} color={colors.dim} />
                      <Text class="font-mono" style={{ fontSize: 11.5, color: colors.muted }}>
                        {modelOnlyLabel()}
                      </Text>
                      <Icon name="chevronDown" size={11} color={colors.dim} />
                    </View>
                  }
                />

                <If when={s.availableEfforts().length > 0}>
                  <Select
                    items={effortOnlyOptions()}
                    value={`effort:${s.selectedEffort() ?? ""}`}
                    onChange={s.selectModelOrEffort}
                    trigger={
                      <View class="flex-row items-center gap-1 px-1.5 py-0.5 rounded-md">
                        <Icon name="sliders" size={12} color={colors.dim} />
                        <Text class="font-mono" style={{ fontSize: 11.5, color: colors.muted }}>
                          {effortOnlyLabel()}
                        </Text>
                        <Icon name="chevronDown" size={11} color={colors.dim} />
                      </View>
                    }
                  />
                </If>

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
          {renderAttachments()}
          <View class="flex-row items-center gap-2">
          <Button variant="icon" onPress={prependSlash}>
            <Icon name="plus" size={16} color={colors.muted} />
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
                : "Type @ for bots · / for commands"
            }
            onChangeText={(t: string) => s.setDraftText(t)}
            onSubmit={s.submitMessage}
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
          class="flex-col rounded-2xl border p-3.5 gap-2.5"
          style={{
            backgroundColor: colors.raised,
            borderColor: colors.border,
          }}
        >
          {renderPasteNotice()}
          {renderAttachments()}
          <Input
            testID="conversation-composer-input"
            multiline
            autoFocus
            submitBehavior="submit"
            value={s.draft()}
            placeholder="How can I help you today? (@bot to mention)"
            onChangeText={(t: string) => s.setDraftText(t)}
            onSubmit={s.submitMessage}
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
            <Button variant="icon" onPress={prependSlash}>
              <Icon name="plus" size={16} color={colors.muted} />
            </Button>
            <If
              when={s.isRunning()}
              else={
                <Button
                  variant="accent"
                  class="w-8 h-8 rounded-lg flex-row items-center justify-center"
                  style={{ opacity: canSubmit() ? 1 : 0.45 }}
                  onPress={s.submitMessage}
                >
                  <Icon name="arrowUp" size={16} color={colors.accent_foreground} />
                </Button>
              }
            >
              <Button
                variant="accent"
                class="w-8 h-8 rounded-lg flex-row items-center justify-center"
                onPress={s.cancelTurn}
              >
                <Icon name="stop" size={13} color={colors.accent_foreground} />
              </Button>
            </If>
          </View>
        </View>
      )}

      {!props.studio ? (
        <View class="flex-row flex-wrap items-center justify-between px-1 pt-0.5 gap-x-2 gap-y-1">
          <View class="flex-row flex-wrap items-center gap-x-2 gap-y-1">
            <View class="flex-row items-center gap-1">
              <Icon name="monitor" size={14} color={colors.muted} />
              <Select
                items={machineOptions()}
                value={s.selectedMachineId() ?? ""}
                placeholder="This computer"
                onChange={s.selectMachine}
              />
            </View>
            <View class="flex-row items-center gap-1">
              <Icon name="spark" size={14} color={colors.muted} />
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
            <View class="flex-row items-center gap-1">
              <Icon name="folder" size={14} color={colors.muted} />
              <Select
                items={folderOptions()}
                value={currentFolderValue()}
                placeholder="Choose folder"
                searchable
                onChange={s.selectFolder}
              />
            </View>
          </View>
          <View class="flex-row items-center gap-2.5">
            <Select
              items={modelAndEffortOptions()}
              value={`model:${s.selectedModel() ?? ""}`}
              onChange={s.selectModelOrEffort}
              trigger={
                <View class="flex-row items-center gap-1.5 px-2 py-1 rounded-md">
                  <Text
                    class="text-xs"
                    style={{
                      color:
                        s.selectedModel() || s.selectedEffort()
                          ? colors.foreground
                          : colors.muted,
                    }}
                  >
                    {modelAndEffortLabel()}
                  </Text>
                  <Icon name="chevronDown" size={13} color={colors.dim} />
                </View>
              }
            />
            {props.docked ? (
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
