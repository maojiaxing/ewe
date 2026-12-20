import { host, mount, Scroll, signal, Text } from "nsh";
import { agent, theme, type AgentState, type Conversation, type PendingPermission } from "ewe";
import { Button, Icon, View } from "ewe/ui";

interface ApprovalItem {
  conversationId: string;
  conversationTitle: string;
  permission: PendingPermission;
}

interface MemoryCandidateItem {
  scope: string;
  scopeLabel: string;
  summary: string;
  instructions?: string | null;
  currentCount: number;
  candidateCount: number;
  added: Array<{ slug: string; kind: string; line: string }>;
  updated: Array<{
    slug: string;
    before: { line: string };
    after: { kind: string; line: string };
  }>;
  removed: Array<{ slug: string; kind: string; line: string }>;
  unchangedCount: number;
}

function ReviewMod() {
  const colors = theme();
  const params = (host.params ?? {}) as Record<string, unknown>;
  const surfaceStackId =
    typeof params.surfaceStackId === "string" ? params.surfaceStackId : "studio-surface";

  const approvals = signal<ApprovalItem[]>([]);
  const candidates = signal<MemoryCandidateItem[]>([]);
  const loading = signal(false);
  const busyKey = signal<string | null>(null);
  const errorText = signal<string | null>(null);
  const noticeText = signal<string | null>(null);

  const extractApprovals = (sessions: Conversation[]): ApprovalItem[] => {
    const out: ApprovalItem[] = [];
    for (const s of sessions) {
      const perms = Array.isArray(s.pending_permissions) ? s.pending_permissions : [];
      for (const perm of perms) {
        out.push({
          conversationId: s.id,
          conversationTitle: s.title?.trim() || s.id,
          permission: perm,
        });
      }
    }
    return out;
  };

  const applyAgentState = (state: AgentState) => {
    if (Array.isArray(state?.sessions)) {
      approvals.set(extractApprovals(state.sessions));
    }
  };

  const refresh = async () => {
    loading.set(true);
    errorText.set(null);
    try {
      const [agState, projects] = await Promise.all([
        agent.getActive().catch(() => null),
        host.call<any>("v1.projects.list", {}).catch(() => []),
      ]);
      if (agState) applyAgentState(agState);

      const scopeEntries: Array<{ scope: string; label: string }> = [
        { scope: "global", label: "Global" },
        { scope: "ewe", label: "ewe (Studio)" },
      ];
      if (Array.isArray(projects)) {
        for (const p of projects) {
          if (typeof p?.id === "string" && p.id.trim() && !scopeEntries.some((s) => s.scope === p.id)) {
            scopeEntries.push({ scope: p.id, label: String(p.name || p.id) });
          }
        }
      }

      const found: MemoryCandidateItem[] = [];
      await Promise.all(
        scopeEntries.map(async ({ scope, label }) => {
          try {
            const res = await host.call<any>("v1.memory.candidate.get", { scope });
            if (res?.hasCandidate) {
              found.push({
                scope,
                scopeLabel: label,
                summary: String(res.summary || "Memory dreaming candidate"),
                instructions: res.instructions ?? null,
                currentCount: Number(res.currentCount ?? 0),
                candidateCount: Number(res.candidateCount ?? 0),
                added: Array.isArray(res.added) ? res.added : [],
                updated: Array.isArray(res.updated) ? res.updated : [],
                removed: Array.isArray(res.removed) ? res.removed : [],
                unchangedCount: Number(res.unchangedCount ?? 0),
              });
            }
          } catch {}
        }),
      );
      candidates.set(found);
    } catch (err: any) {
      errorText.set(String(err?.message ?? err ?? "Failed to load review queue"));
    } finally {
      loading.set(false);
    }
  };

  const openSession = async (conversationId: string) => {
    await agent.setActive({ conversationId });
    void host.call("v1.command.run", {
      name: "stack.select",
      args: { stackId: surfaceStackId, blockId: "surface-agent" },
    });
  };

  const handleApprove = async (item: ApprovalItem, allow: boolean) => {
    const key = `perm:${item.permission.request_id}`;
    if (busyKey()) return;
    busyKey.set(key);
    errorText.set(null);
    noticeText.set(null);
    try {
      await agent.approve({
        conversationId: item.conversationId,
        requestId: item.permission.request_id,
        allow,
      });
      noticeText.set(allow ? "Approved permission request" : "Denied permission request");
      await refresh();
    } catch (err: any) {
      errorText.set(String(err?.message ?? err ?? "Approval action failed"));
    } finally {
      busyKey.set(null);
    }
  };

  const handleCandidate = async (scope: string, action: "apply" | "discard") => {
    const key = `mem:${scope}`;
    if (busyKey()) return;
    busyKey.set(key);
    errorText.set(null);
    noticeText.set(null);
    try {
      await host.call(
        action === "apply" ? "v1.memory.candidate.apply" : "v1.memory.candidate.discard",
        { scope },
      );
      noticeText.set(
        action === "apply"
          ? `Applied memory candidate for ${scope}`
          : `Discarded memory candidate for ${scope}`,
      );
      await refresh();
    } catch (err: any) {
      errorText.set(String(err?.message ?? err ?? "Candidate operation failed"));
    } finally {
      busyKey.set(null);
    }
  };

  agent.onChange(applyAgentState);
  host.on("v1.memory.changed", () => {
    void refresh();
  });

  void refresh();

  const totalPending = () => approvals().length + candidates().length;

  return (
    <View
      testID="review-surface"
      class="flex-1 flex-col"
      style={{ backgroundColor: colors.background }}
    >
      {/* 40px sub-header */}
      <View
        class="h-10 flex-row items-center justify-between px-4 border-b"
        style={{
          backgroundColor: colors.background,
          borderColor: colors.border,
        }}
      >
        <View class="flex-row items-center gap-2">
          <Icon name="checkCircle" size={14} color={colors.muted} />
          <Text class="font-mono text-xs font-semibold" style={{ color: colors.foreground }}>
            Review Inbox
          </Text>
          <View
            class="px-1.5 py-0.5 rounded-md"
            style={{ backgroundColor: colors.raised }}
          >
            <Text class="font-mono" style={{ fontSize: 10.5, color: colors.muted }}>
              {`${totalPending()} pending`}
            </Text>
          </View>
        </View>
        <View class="flex-row items-center gap-1.5">
          <Button
            variant="ghost"
            testID="review-refresh"
            class="h-7 px-2 rounded-md"
            onPress={refresh}
          >
            <Text class="font-mono text-xs" style={{ color: colors.muted }}>
              {loading() ? "Refreshing..." : "Refresh"}
            </Text>
          </Button>
          <Button
            variant="ghost"
            testID="review-back-agent"
            class="h-7 px-2 rounded-md"
            onPress={() =>
              host.call("v1.command.run", {
                name: "stack.select",
                args: { stackId: surfaceStackId, blockId: "surface-agent" },
              })
            }
          >
            <Text class="font-mono text-xs" style={{ color: colors.dim }}>
              Agent ↗
            </Text>
          </Button>
        </View>
      </View>

      <If when={Boolean(errorText())}>
        <View
          class="px-4 py-2 border-b"
          style={{ backgroundColor: colors.surface, borderColor: colors.blocked }}
        >
          <Text class="text-xs" style={{ color: colors.blocked }}>
            {errorText() || ""}
          </Text>
        </View>
      </If>

      <If when={Boolean(noticeText())}>
        <View
          class="px-4 py-1.5 border-b"
          style={{ backgroundColor: colors.surface, borderColor: colors.border }}
        >
          <Text class="text-xs" style={{ color: colors.done }}>
            {noticeText() || ""}
          </Text>
        </View>
      </If>

      <Scroll class="flex-1">
        <View class="w-full flex-col items-center px-6 py-5">
          <View class="w-full flex-col gap-6" style={{ maxWidth: 960 }}>
            <If when={totalPending() === 0}>
              <View
                testID="review-empty"
                class="rounded-xl border p-8 flex-col items-center justify-center gap-2"
                style={{
                  backgroundColor: colors.surface,
                  borderColor: colors.border,
                }}
              >
                <Icon name="checkCircle" size={22} color={colors.done} />
                <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
                  Nothing waiting on your review
                </Text>
                <Text class="text-xs text-center" style={{ color: colors.dim }}>
                  Pending agent permission approvals and memory dreaming diffs across all sessions will collect here.
                </Text>
              </View>
            </If>

            {/* Section 1: Pending Permissions */}
            <If when={approvals().length > 0}>
              <View class="flex-col gap-2.5">
                <Text
                  class="font-mono"
                  style={{
                    fontSize: 10.5,
                    fontWeight: "600",
                    letterSpacing: 1.1,
                    color: colors.dim,
                  }}
                >
                  {`PENDING PERMISSIONS (${approvals().length})`}
                </Text>
                <Each of={approvals()} key={(it) => it.permission.request_id}>
                  {(item) => {
                    const isBusy = () => busyKey() === `perm:${item().permission.request_id}`;
                    return (
                      <View
                        testID={`review-perm-${item().permission.request_id}`}
                        class="rounded-xl border p-3.5 flex-col gap-2.5"
                        style={{
                          backgroundColor: colors.surface,
                          borderColor: colors.blocked,
                        }}
                      >
                        <View class="flex-row items-center justify-between gap-2">
                          <Text class="text-xs font-semibold" style={{ color: colors.foreground }}>
                            {item().conversationTitle}
                          </Text>
                          <Button
                            variant="ghost"
                            class="px-2 py-0.5 rounded"
                            onPress={() => openSession(item().conversationId)}
                          >
                            <Text class="font-mono" style={{ fontSize: 11, color: colors.dim }}>
                              Open session ↗
                            </Text>
                          </Button>
                        </View>
                        <Text class="font-mono text-xs" style={{ color: colors.muted }}>
                          {item().permission.summary}
                        </Text>
                        <View class="flex-row items-center gap-2">
                          <Button
                            variant="accent"
                            label={isBusy() ? "Working..." : "Allow"}
                            disabled={busyKey() !== null}
                            onPress={() => handleApprove(item(), true)}
                          />
                          <Button
                            variant="surface"
                            label="Deny"
                            disabled={busyKey() !== null}
                            onPress={() => handleApprove(item(), false)}
                          />
                        </View>
                      </View>
                    );
                  }}
                </Each>
              </View>
            </If>

            {/* Section 2: Memory Candidate Diffs */}
            <If when={candidates().length > 0}>
              <View class="flex-col gap-3">
                <Text
                  class="font-mono"
                  style={{
                    fontSize: 10.5,
                    fontWeight: "600",
                    letterSpacing: 1.1,
                    color: colors.dim,
                  }}
                >
                  {`MEMORY CANDIDATE DIFFS (${candidates().length})`}
                </Text>
                <Each of={candidates()} key={(c) => c.scope}>
                  {(cand) => {
                    const isBusy = () => busyKey() === `mem:${cand().scope}`;
                    return (
                      <View
                        testID={`review-candidate-${cand().scope}`}
                        class="rounded-xl border p-4 flex-col gap-3"
                        style={{
                          backgroundColor: colors.surface,
                          borderColor: colors.border,
                        }}
                      >
                        <View class="flex-row items-center justify-between gap-2">
                          <View class="flex-col gap-0.5 flex-1">
                            <View class="flex-row items-center gap-2">
                              <Text class="text-sm font-medium" style={{ color: colors.foreground }}>
                                {cand().scopeLabel}
                              </Text>
                              <Text class="font-mono text-xs" style={{ color: colors.dim }}>
                                {`${cand().currentCount} → ${cand().candidateCount} entries`}
                              </Text>
                            </View>
                            <Text class="text-xs" style={{ color: colors.muted }}>
                              {cand().summary}
                            </Text>
                          </View>
                          <View class="flex-row items-center gap-1.5">
                            <Button
                              variant="accent"
                              testID={`review-apply-${cand().scope}`}
                              label={isBusy() ? "Applying..." : "Apply"}
                              disabled={busyKey() !== null}
                              onPress={() => handleCandidate(cand().scope, "apply")}
                            />
                            <Button
                              variant="ghost"
                              testID={`review-discard-${cand().scope}`}
                              label="Discard"
                              disabled={busyKey() !== null}
                              onPress={() => handleCandidate(cand().scope, "discard")}
                            />
                          </View>
                        </View>

                        <View class="flex-col gap-1.5">
                          <Each of={cand().added} key={(e) => `a-${e.slug}`}>
                            {(entry) => (
                              <View
                                class="rounded-lg border px-2.5 py-1.5 flex-col gap-0.5"
                                style={{
                                  backgroundColor: colors.background,
                                  borderColor: colors.done,
                                }}
                              >
                                <Text class="font-mono text-xs font-medium" style={{ color: colors.done }}>
                                  {`+ ${entry().slug} [${entry().kind}]`}
                                </Text>
                                <Text class="text-xs" style={{ color: colors.foreground }}>
                                  {entry().line}
                                </Text>
                              </View>
                            )}
                          </Each>
                          <Each of={cand().updated} key={(e) => `u-${e.slug}`}>
                            {(pair) => (
                              <View
                                class="rounded-lg border px-2.5 py-1.5 flex-col gap-0.5"
                                style={{
                                  backgroundColor: colors.background,
                                  borderColor: colors.working,
                                }}
                              >
                                <Text class="font-mono text-xs font-medium" style={{ color: colors.working }}>
                                  {`~ ${pair().slug} [${pair().after.kind}]`}
                                </Text>
                                <Text class="text-xs" style={{ color: colors.dim }}>
                                  {`- ${pair().before.line}`}
                                </Text>
                                <Text class="text-xs" style={{ color: colors.foreground }}>
                                  {`+ ${pair().after.line}`}
                                </Text>
                              </View>
                            )}
                          </Each>
                          <Each of={cand().removed} key={(e) => `r-${e.slug}`}>
                            {(entry) => (
                              <View
                                class="rounded-lg border px-2.5 py-1.5 flex-col gap-0.5"
                                style={{
                                  backgroundColor: colors.background,
                                  borderColor: colors.blocked,
                                }}
                              >
                                <Text class="font-mono text-xs font-medium" style={{ color: colors.blocked }}>
                                  {`- ${entry().slug} [${entry().kind}]`}
                                </Text>
                                <Text class="text-xs" style={{ color: colors.dim }}>
                                  {entry().line}
                                </Text>
                              </View>
                            )}
                          </Each>
                        </View>
                      </View>
                    );
                  }}
                </Each>
              </View>
            </If>
          </View>
        </View>
      </Scroll>
    </View>
  );
}

mount(ReviewMod);
