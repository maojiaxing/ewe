import { signal, Text, View } from "nsh";
import { Button, Link } from "nsh/base";
import { theme } from "ewe";
import { Icon } from "ewe/ui";

export interface DecisionOption {
  id: string;
  label: string;
  description?: string;
  recommended?: boolean;
}

export interface DecisionQuestion {
  id: string;
  title: string;
  options: DecisionOption[];
}

export interface DecisionCardSpec {
  title?: string;
  summary?: string;
  previewUrl?: string;
  questions: DecisionQuestion[];
}

export interface ParsedAssistantContent {
  markdown: string;
  decisions: DecisionCardSpec[];
  previewUrls: string[];
}

const LOOPBACK_PREVIEW_URL_RE =
  /http:\/\/(?:127\.0\.0\.1|localhost):\d+\/__dev\/preview\.html\?ticket=[0-9a-f]{48}/gi;

const DECISION_FENCE_RE = /```ewe-decision\s*\r?\n([\s\S]*?)```/g;

export function isValidLoopbackPreviewUrl(raw: unknown): raw is string {
  if (typeof raw !== "string") return false;
  const trimmed = raw.trim();
  return /^http:\/\/(?:127\.0\.0\.1|localhost):\d+\/__dev\/preview\.html\?ticket=[0-9a-f]{48}$/i.test(
    trimmed,
  );
}

function normalizeOptions(raw: unknown): DecisionOption[] {
  if (!Array.isArray(raw)) return [];
  const out: DecisionOption[] = [];
  for (let i = 0; i < raw.length; i++) {
    const item = raw[i];
    if (!item || typeof item !== "object") continue;
    const rec = item as Record<string, unknown>;
    const label = typeof rec.label === "string" ? rec.label.trim() : "";
    if (!label) continue;
    const id =
      typeof rec.id === "string" && rec.id.trim().length > 0
        ? rec.id.trim()
        : String(i + 1);
    const description =
      typeof rec.description === "string" && rec.description.trim().length > 0
        ? rec.description.trim()
        : undefined;
    out.push({
      id,
      label,
      description,
      recommended: Boolean(rec.recommended),
    });
  }
  return out;
}

function parseDecisionBlock(rawJson: string): DecisionCardSpec | null {
  try {
    const parsed = JSON.parse(rawJson.trim());
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return null;
    const obj = parsed as Record<string, unknown>;
    const title =
      typeof obj.title === "string" && obj.title.trim().length > 0
        ? obj.title.trim()
        : undefined;
    const summary =
      typeof obj.summary === "string" && obj.summary.trim().length > 0
        ? obj.summary.trim()
        : undefined;
    const previewUrl = isValidLoopbackPreviewUrl(obj.previewUrl)
      ? obj.previewUrl.trim()
      : undefined;

    let questions: DecisionQuestion[] = [];
    if (Array.isArray(obj.questions)) {
      for (let i = 0; i < obj.questions.length; i++) {
        const q = obj.questions[i];
        if (!q || typeof q !== "object") continue;
        const qObj = q as Record<string, unknown>;
        const opts = normalizeOptions(qObj.options);
        if (opts.length === 0) continue;
        questions.push({
          id:
            typeof qObj.id === "string" && qObj.id.trim().length > 0
              ? qObj.id.trim()
              : `q${i + 1}`,
          title:
            typeof qObj.title === "string" && qObj.title.trim().length > 0
              ? qObj.title.trim()
              : `Decision ${i + 1}`,
          options: opts,
        });
      }
    } else if (Array.isArray(obj.options)) {
      const opts = normalizeOptions(obj.options);
      if (opts.length > 0) {
        questions = [
          {
            id: "decision",
            title: title ?? "请选择方案",
            options: opts,
          },
        ];
      }
    }

    if (questions.length === 0) return null;
    return { title, summary, previewUrl, questions };
  } catch {
    return null;
  }
}

export function parseAssistantContent(raw: string): ParsedAssistantContent {
  if (!raw) {
    return { markdown: "", decisions: [], previewUrls: [] };
  }
  const decisions: DecisionCardSpec[] = [];
  const seenPreviewUrls = new Set<string>();

  const stripped = raw.replace(DECISION_FENCE_RE, (full, body: string) => {
    const card = parseDecisionBlock(body);
    if (!card) return full;
    decisions.push(card);
    if (card.previewUrl) seenPreviewUrls.add(card.previewUrl);
    return "";
  });

  const extraPreviewUrls: string[] = [];
  for (const match of stripped.matchAll(LOOPBACK_PREVIEW_URL_RE)) {
    const url = match[0];
    if (!seenPreviewUrls.has(url)) {
      seenPreviewUrls.add(url);
      extraPreviewUrls.push(url);
    }
  }

  return {
    markdown: stripped.replace(/\n{3,}/g, "\n\n").trim(),
    decisions,
    previewUrls: extraPreviewUrls,
  };
}

export function formatDecisionReply(
  spec: DecisionCardSpec,
  selections: Record<string, string>,
): string {
  const parts: string[] = [];
  for (const q of spec.questions) {
    const pickedId = selections[q.id];
    const opt = q.options.find((o) => o.id === pickedId);
    if (!opt) continue;
    if (spec.questions.length === 1) {
      parts.push(`选择 ${opt.id}（${opt.label}）`);
    } else {
      parts.push(`${q.title}: ${opt.id}（${opt.label}）`);
    }
  }
  return parts.join("；");
}

export interface DecisionCardProps {
  spec: DecisionCardSpec;
  cardIndex: number;
  disabled: () => boolean;
  onConfirmSend: (text: string) => void;
  onFillDraft: (text: string) => void;
}

export function DecisionCard(props: DecisionCardProps) {
  const colors = theme();
  const initialSelection: Record<string, string> = {};
  for (const q of props.spec.questions) {
    const rec = q.options.find((o) => o.recommended) ?? q.options[0];
    if (rec) initialSelection[q.id] = rec.id;
  }

  const selections = signal<Record<string, string>>(initialSelection);
  const submitted = signal(false);

  const selectOption = (questionId: string, optionId: string) => {
    selections.update((prev) => ({ ...prev, [questionId]: optionId }));
  };

  const replyText = () => formatDecisionReply(props.spec, selections());
  const canSubmit = () => !props.disabled() && !submitted() && replyText().length > 0;

  return (
    <View
      testID={`decision-card-${props.cardIndex}`}
      class="w-full rounded-xl border p-3.5 flex-col gap-3"
      style={{
        backgroundColor: colors.surface,
        borderColor: colors.border,
      }}
    >
      <If when={Boolean(props.spec.title || props.spec.summary)}>
        <View class="flex-col gap-1">
          <If when={Boolean(props.spec.title)}>
            <Text class="text-sm font-semibold" style={{ color: colors.foreground }}>
              {props.spec.title!}
            </Text>
          </If>
          <If when={Boolean(props.spec.summary)}>
            <Text class="text-xs" style={{ color: colors.muted }}>
              {props.spec.summary!}
            </Text>
          </If>
        </View>
      </If>

      <If when={Boolean(props.spec.previewUrl)}>
        <View
          testID={`decision-card-preview-${props.cardIndex}`}
          class="flex-row items-center justify-between px-2.5 py-2 rounded-lg border gap-2"
          style={{
            backgroundColor: colors.chrome,
            borderColor: colors.border,
          }}
        >
          <View class="flex-row items-center gap-2 flex-1" style={{ minWidth: 0 }}>
            <Icon name="monitor" size={14} color={colors.accent} />
            <Text class="text-xs" style={{ color: colors.foreground }}>
              临时隔离预览已就绪
            </Text>
          </View>
          <Link
            href={props.spec.previewUrl!}
            openWith="system"
            class="text-xs font-medium"
            style={{ color: colors.accent }}
          >
            打开临时预览
          </Link>
        </View>
      </If>

      <View class="flex-col gap-2.5">
        <Each of={props.spec.questions} key={(q) => q.id}>
          {(q) => (
            <View class="flex-col gap-1.5">
              <If when={props.spec.questions.length > 1 || !props.spec.title}>
                <Text class="text-xs font-medium" style={{ color: colors.muted }}>
                  {q().title}
                </Text>
              </If>
              <View class="flex-col gap-1.5">
                <Each of={q().options} key={(o) => o.id}>
                  {(opt) => {
                    const isSelected = () => selections()[q().id] === opt().id;
                    return (
                      <Button
                        testID={`decision-opt-${q().id}-${opt().id}`}
                        class="w-full px-3 py-2 rounded-lg border flex-row items-start justify-between gap-2"
                        style={{
                          backgroundColor: isSelected() ? colors.selected : colors.background,
                          borderColor: isSelected() ? colors.accent : colors.border,
                          color: colors.muted,
                        }}
                        hoverStyle={{ backgroundColor: colors.hover }}
                        onPress={() => selectOption(q().id, opt().id)}
                      >
                        <View class="flex-col gap-0.5 flex-1" style={{ minWidth: 0 }}>
                          <View class="flex-row items-center gap-1.5 flex-wrap">
                            <Text
                              class="text-xs font-semibold"
                              style={{
                                color: isSelected() ? colors.accent : colors.muted,
                              }}
                            >
                              {opt().id}
                            </Text>
                            <Text
                              class="text-xs font-medium"
                              style={{ color: colors.foreground }}
                            >
                              {opt().label}
                            </Text>
                            <If when={Boolean(opt().recommended)}>
                              <Text
                                style={{
                                  fontSize: 10.5,
                                  color: colors.done,
                                }}
                              >
                                推荐
                              </Text>
                            </If>
                          </View>
                          <If when={Boolean(opt().description)}>
                            <Text class="text-xs" style={{ color: colors.dim }}>
                              {opt().description!}
                            </Text>
                          </If>
                        </View>
                        <If when={isSelected()}>
                          <Icon name="check" size={14} color={colors.accent} />
                        </If>
                      </Button>
                    );
                  }}
                </Each>
              </View>
            </View>
          )}
        </Each>
      </View>

      <View class="flex-row items-center justify-between gap-2 pt-1">
        <Text class="text-xs flex-1" style={{ color: colors.dim, minWidth: 0 }}>
          {submitted() ? "已提交选择" : replyText()}
        </Text>
        <View class="flex-row items-center gap-1.5" style={{ flexShrink: 0 }}>
          <Button
            testID={`decision-fill-${props.cardIndex}`}
            class="px-2.5 py-1 rounded-lg border"
            style={{
              backgroundColor: colors.surface,
              borderColor: colors.border,
              color: colors.foreground,
            }}
            hoverStyle={{ backgroundColor: colors.hover }}
            onPress={() => {
              const text = replyText();
              if (text) props.onFillDraft(text);
            }}
          >
            <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
              填入草稿
            </Text>
          </Button>
          <Button
            testID={`decision-confirm-${props.cardIndex}`}
            class="px-3 py-1 rounded-lg"
            style={{
              backgroundColor: colors.accent,
              color: colors.accent_foreground,
            }}
            hoverStyle={{ opacity: 0.9 }}
            disabled={!canSubmit()}
            onPress={() => {
              const text = replyText();
              if (!text) return;
              submitted.set(true);
              props.onConfirmSend(text);
            }}
          >
            <Text class="text-xs font-medium" style={{ color: colors.accent_foreground }}>
              {submitted() ? "已确认" : "确认发送"}
            </Text>
          </Button>
        </View>
      </View>
    </View>
  );
}

export interface PreviewLinkBannerProps {
  url: string;
  index: number;
}

export function PreviewLinkBanner(props: PreviewLinkBannerProps) {
  const colors = theme();
  return (
    <View
      testID={`preview-link-banner-${props.index}`}
      class="w-full flex-row items-center justify-between px-3 py-2 rounded-xl border gap-2"
      style={{
        backgroundColor: colors.surface,
        borderColor: colors.border,
      }}
    >
      <View class="flex-row items-center gap-2 flex-1" style={{ minWidth: 0 }}>
        <Icon name="monitor" size={14} color={colors.accent} />
        <Text class="text-xs font-medium" style={{ color: colors.foreground }}>
          隔离预览链接（本机临时有效）
        </Text>
      </View>
      <Link
        href={props.url}
        openWith="system"
        class="text-xs font-medium"
        style={{ color: colors.accent }}
      >
        打开预览
      </Link>
    </View>
  );
}
