import { Scroll, Text, View } from "nsh";
import { Button } from "nsh/base";
import { theme } from "ewe";
import { Icon, type IconName } from "ewe/ui";
import {
  withAlpha,
  type SlashCommandItem,
  type SlashCommandKind,
  type SlashCommandSource,
} from "./types";

export type ParsedSlashTrigger =
  | {
      mode: "command";
      prefix: string;
      query: string;
    }
  | {
      mode: "arg";
      prefix: string;
      command: "model" | "effort" | "bot";
      query: string;
    };

/**
 * 解析草稿中的斜杠命令触发上下文：
 * - 行首 `/` 或 `@bot /` 触发主命令与 Skills 菜单；
 * - `/model `、`/effort `、`/bot ` 触发二级参数补全。
 */
export function parseSlashTrigger(draft: string): ParsedSlashTrigger | null {
  if (!draft || draft.includes("\n")) return null;
  const argMatch = draft.match(/^(@[a-zA-Z0-9_-]+\s+)?\/(model|effort|bot)\s+(.*)$/i);
  if (argMatch) {
    return {
      mode: "arg",
      prefix: argMatch[1] ?? "",
      command: argMatch[2].toLowerCase() as "model" | "effort" | "bot",
      query: argMatch[3] ?? "",
    };
  }
  const cmdMatch = draft.match(/^(@[a-zA-Z0-9_-]+\s+)?\/([a-zA-Z0-9_.:-]*)$/);
  if (cmdMatch) {
    return {
      mode: "command",
      prefix: cmdMatch[1] ?? "",
      query: cmdMatch[2] ?? "",
    };
  }
  return null;
}

export interface SlashArgCandidate {
  id: string;
  value: string;
  label: string;
  description?: string;
  badge?: string;
}

export type SlashMenuEntry =
  | {
      kind: "command";
      id: string;
      group: string;
      item: SlashCommandItem;
    }
  | {
      kind: "arg";
      id: string;
      group: string;
      command: "model" | "effort" | "bot";
      arg: SlashArgCandidate;
    };

export function filterSlashCommands(
  commands: readonly SlashCommandItem[],
  query: string,
): SlashCommandItem[] {
  const q = query.trim().toLowerCase();
  if (!q) return [...commands];
  return commands
    .filter(
      (c) =>
        c.name.toLowerCase().includes(q) ||
        c.description.toLowerCase().includes(q) ||
        (c.source && c.source.toLowerCase().includes(q)),
    )
    .sort((a, b) => {
      const aStarts = a.name.toLowerCase().startsWith(q) ? 0 : 1;
      const bStarts = b.name.toLowerCase().startsWith(q) ? 0 : 1;
      if (aStarts !== bStarts) return aStarts - bStarts;
      return 0;
    });
}

export function groupLabelForCommand(item: SlashCommandItem): string {
  if (item.recommended) return "Recommended";
  switch (item.kind) {
    case "skill":
      return "Skills";
    case "prompt_command":
      return "Commands";
    case "agent_native":
      return item.source === "mcp" ? "MCP Prompts" : "Agent Commands";
    case "builtin":
      return "Workspace";
  }
}

function iconForKind(kind: SlashCommandKind): IconName {
  switch (kind) {
    case "skill":
      return "spark";
    case "prompt_command":
      return "fileText";
    case "agent_native":
      return "terminal";
    case "builtin":
      return "sliders";
  }
}

function sourceBadgeLabel(kind: SlashCommandKind, source: SlashCommandSource): string {
  if (kind === "skill") {
    return source === "workspace" ? "Project Skill" : source === "user" ? "User Skill" : "Skill";
  }
  if (kind === "prompt_command") {
    return source === "workspace" ? "Project" : "User";
  }
  if (kind === "agent_native") {
    return source === "mcp" ? "MCP" : "Agent";
  }
  return "Built-in";
}

export interface SlashMenuProps {
  entries: () => SlashMenuEntry[];
  activeIndex: () => number;
  untrustedWorkspaceSkills: () => boolean;
  onSelect: (entry: SlashMenuEntry) => void;
  onDismiss: () => void;
}

/**
 * Claude Desktop 风格斜杠命令与 Skills 分组补全浮层：
 * 支持技能激活、Markdown 自定义命令、ACP 原生命令及 `/model` `/effort` `/bot` 二级参数补全。
 */
export function SlashMenu(props: SlashMenuProps) {
  const colors = theme();

  const groupedRows = () => {
    const list = props.entries();
    const rows: Array<
      | { type: "header"; key: string; label: string }
      | { type: "item"; key: string; index: number; entry: SlashMenuEntry }
    > = [];
    let lastGroup = "";
    for (let i = 0; i < list.length; i++) {
      const entry = list[i];
      if (entry.group !== lastGroup) {
        lastGroup = entry.group;
        rows.push({ type: "header", key: `hdr:${entry.group}`, label: entry.group });
      }
      rows.push({ type: "item", key: entry.id, index: i, entry });
    }
    return rows;
  };

  return (
    <If when={props.entries().length > 0}>
      <View
        testID="conversation-slash-menu"
        class="flex-col w-full rounded-xl border overflow-hidden"
        style={{
          backgroundColor: colors.popover,
          borderColor: colors.border,
          boxShadow: "0 8px 24px rgba(0, 0, 0, 0.18)",
        }}
      >
        <View
          class="flex-row items-center justify-between px-3 py-1.5 border-b"
          style={{ borderColor: colors.border }}
        >
          <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
            Commands & Skills
          </Text>
          <View class="flex-row items-center gap-2">
            <Text class="font-mono" style={{ fontSize: 10.5, color: colors.dim }}>
              ↑↓ Navigate · ↵ Select · Esc
            </Text>
            <Button
              testID="conversation-slash-menu-close"
              class="w-7 h-7 rounded-md flex-row items-center justify-center"
              style={{ backgroundColor: "transparent", color: colors.muted }}
              hoverStyle={{ backgroundColor: colors.hover }}
              onPress={props.onDismiss}
            >
              <Icon name="close" size={11} color={colors.muted} />
            </Button>
          </View>
        </View>

        <Scroll style={{ maxHeight: 264 }}>
          <View class="flex-col p-1.5 gap-0.5">
            <Each of={groupedRows()} key={(r) => r.key}>
              {(row) => {
                const cur = row();
                if (cur.type === "header") {
                  return (
                    <View class="px-2.5 pt-1.5 pb-0.5">
                      <Text
                        class="font-mono"
                        style={{ fontSize: 10, color: colors.dim, letterSpacing: 0.4 }}
                      >
                        {cur.label.toUpperCase()}
                      </Text>
                    </View>
                  );
                }

                const isSelected = () => props.activeIndex() === cur.index;
                const entry = cur.entry;
                if (entry.kind === "arg") {
                  return (
                    <Button
                      testID={`conversation-slash-arg-${entry.arg.id}`}
                      class="w-full px-2.5 py-1.5 rounded-lg flex-row items-center justify-between gap-2"
                      style={{
                        backgroundColor: isSelected()
                          ? withAlpha(colors.accent, 0.14)
                          : "transparent",
                        color: colors.muted,
                      }}
                      hoverStyle={{ backgroundColor: colors.hover }}
                      onPress={() => props.onSelect(entry)}
                    >
                      <View class="flex-row items-center gap-2">
                        <Icon
                          name={entry.command === "bot" ? "plugins" : "sliders"}
                          size={13}
                          color={isSelected() ? colors.accent : colors.muted}
                        />
                        <Text
                          class="text-xs font-medium"
                          style={{ color: isSelected() ? colors.accent : colors.foreground }}
                        >
                          {entry.arg.label}
                        </Text>
                      </View>
                      <View class="flex-row items-center gap-1.5 flex-1 justify-end">
                        <If when={Boolean(entry.arg.description)}>
                          <Text
                            class="text-xs"
                            style={{
                              color: colors.muted,
                              numberOfLines: 1,
                              textAlign: "right",
                            }}
                          >
                            {entry.arg.description || ""}
                          </Text>
                        </If>
                        <If when={Boolean(entry.arg.badge)}>
                          <View
                            class="px-1.5 py-0.5 rounded"
                            style={{ backgroundColor: colors.surface }}
                          >
                            <Text class="font-mono" style={{ fontSize: 10, color: colors.dim }}>
                              {entry.arg.badge || ""}
                            </Text>
                          </View>
                        </If>
                      </View>
                    </Button>
                  );
                }

                const item = entry.item;
                const badge = sourceBadgeLabel(item.kind, item.source);
                return (
                  <Button
                    testID={`conversation-slash-item-${item.name}`}
                    class="w-full px-2.5 py-1.5 rounded-lg flex-row items-center justify-between gap-2"
                    style={{
                      backgroundColor: isSelected()
                        ? withAlpha(colors.accent, 0.14)
                        : "transparent",
                      color: colors.muted,
                    }}
                    hoverStyle={{ backgroundColor: colors.hover }}
                    onPress={() => props.onSelect(entry)}
                  >
                    <View class="flex-row items-center gap-2">
                      <Icon
                        name={iconForKind(item.kind)}
                        size={13}
                        color={
                          item.kind === "skill" || isSelected()
                            ? colors.accent
                            : colors.muted
                        }
                      />
                      <Text
                        class="text-xs font-medium"
                        style={{ color: isSelected() ? colors.accent : colors.foreground }}
                      >
                        {`/${item.name}`}
                      </Text>
                      <If when={Boolean(item.argumentHint)}>
                        <Text class="font-mono" style={{ fontSize: 11, color: colors.dim }}>
                          {item.argumentHint || ""}
                        </Text>
                      </If>
                    </View>
                    <View class="flex-row items-center gap-2 flex-1 justify-end">
                      <If when={Boolean(item.description)}>
                        <Text
                          class="text-xs flex-1"
                          style={{
                            color: colors.muted,
                            numberOfLines: 1,
                            textAlign: "right",
                          }}
                        >
                          {item.description}
                        </Text>
                      </If>
                      <View
                        class="px-1.5 py-0.5 rounded"
                        style={{
                          backgroundColor:
                            item.kind === "skill"
                              ? withAlpha(colors.accent, 0.12)
                              : colors.surface,
                        }}
                      >
                        <Text
                          class="font-mono"
                          style={{
                            fontSize: 10,
                            color: item.kind === "skill" ? colors.accent : colors.dim,
                          }}
                        >
                          {badge}
                        </Text>
                      </View>
                    </View>
                  </Button>
                );
              }}
            </Each>
          </View>
        </Scroll>

        <If when={props.untrustedWorkspaceSkills()}>
          <View
            testID="conversation-slash-untrusted-notice"
            class="flex-row items-center gap-1.5 px-3 py-1.5 border-t"
            style={{ borderColor: colors.border, backgroundColor: colors.surface }}
          >
            <Icon name="alertTriangle" size={12} color={colors.working} />
            <Text class="text-xs" style={{ color: colors.muted }}>
              Workspace skills/commands detected — approve project trust to enable them.
            </Text>
          </View>
        </If>
      </View>
    </If>
  );
}
