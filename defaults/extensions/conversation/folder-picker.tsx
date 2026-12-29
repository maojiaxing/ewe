import { computed, Scroll, signal, Text, View } from "nsh";
import { Button, Input, Popover } from "nsh/base";
import { agent, theme, usePanelProps, workspace } from "ewe";
import { Icon, type IconName } from "ewe/ui";
import type { ConversationStore } from "./store";
import { withAlpha } from "./types";

type Panel = "folders" | "environments";
type Folder = { value: string; name: string; path?: string | null };
type RowOptions = {
  icon?: IconName;
  selected?: boolean;
  submenu?: Panel;
  id?: string;
  path?: string | null;
};

function basename(path: string) {
  return path.split(/[\\/]/).filter(Boolean).pop() || path;
}

export function FolderPicker({ store: s }: { store: ConversationStore }) {
  const colors = theme();
  const { pickFolder } = usePanelProps<{ pickFolder?: () => Promise<string | null> }>();
  const session = signal<string | null>(null);
  const open = () => session() === s.conversationId();
  const panel = signal<Panel | null>(null);
  const query = signal("");
  const filter = signal("");
  const narrow = () => (workspace.chrome()?.viewportWidth ?? 1024) < 610;
  const border = () => withAlpha(colors.foreground, 0.13);
  const current = () => {
    if (s.selectedProjectId()) return `project:${s.selectedProjectId()}`;
    return s.selectedCwd() ? `dir:${s.selectedCwd()}` : "";
  };
  const label = () => s.projects().find((p) => p.id === s.selectedProjectId())?.name
    || (s.selectedCwd() ? basename(s.selectedCwd()!) : "Choose folder");

  const folders = computed(() => {
    const list = new Map<string, Folder>();
    for (const p of s.projects()) {
      const value = `project:${p.id}`;
      list.set(value, { value, name: p.name, path: p.workspace_path });
    }
    const addPath = (path: string) => {
      const value = `dir:${path}`;
      list.set(value, { value, name: basename(path), path });
    };
    const cwd = s.selectedCwd();
    if (cwd && !s.selectedProjectId()) addPath(cwd);
    const recent = new Set<string>();
    if (list.has(current())) recent.add(current());
    const localId = s.machines().find((m) => m.is_local)?.machine_id;
    for (const c of agent.sessions()) {
      if (!c.project_id) {
        const machine = c.machine_id === localId ? null : c.machine_id ?? null;
        if (!c.cwd || machine !== s.selectedMachineId()) continue;
        addPath(c.cwd);
      }
      const key = c.project_id ? `project:${c.project_id}` : `dir:${c.cwd}`;
      if (recent.size < 2 && list.has(key)) recent.add(key);
    }
    for (const dir of s.localDirs()) addPath(dir.path);
    return { all: [...list.values()], recent: [...recent].map((key) => list.get(key)!) };
  });

  function show(next: Panel | null) {
    if (panel() === next) return;
    filter.set("");
    panel.set(next);
  }
  function setOpen(next: boolean) {
    show(null);
    query.set("");
    session.set(next ? s.conversationId() : null);
  }
  function choose(value: string) {
    setOpen(false);
    void s.selectFolder(value);
  }
  async function openFolder() {
    if (!pickFolder) return;
    const conversation = s.conversationId();
    setOpen(false);
    try {
      const path = await pickFolder();
      if (path && conversation === s.conversationId()) await s.selectFolder(`dir:${path}`);
    } catch {
      if (conversation === s.conversationId()) s.showPasteNotice("无法打开系统文件夹选择框，请重试。");
    }
  }

  const card = (width: number) => ({
    width: Math.min(width, (workspace.chrome()?.viewportWidth ?? 1024) - 24),
    backgroundColor: colors.popover,
    borderColor: border(),
    boxShadow: "0 4px 16px rgba(0, 0, 0, 0.12)",
  });
  const row = (name: string, press: () => void, opts: RowOptions = {}) => (
    <Button
      testID={opts.id}
      tooltip={opts.path || undefined}
      selected={opts.selected}
      class="w-full h-7 rounded-md flex-row items-center px-2 gap-2"
      style={{
        backgroundColor: opts.submenu && panel() === opts.submenu ? colors.hover : "transparent",
        color: colors.muted,
      }}
      hoverStyle={{ backgroundColor: colors.hover }}
      onMouseEnter={() => { if (opts.submenu && !narrow()) show(opts.submenu); }}
      onPress={press}
    >
      {opts.icon ? <Icon name={opts.icon} size={16} color={colors.foreground} /> : null}
      <Text class="flex-1 text-sm" numberOfLines={1} style={{ color: colors.foreground }}>{name}</Text>
      {opts.submenu ? <Icon name="chevronRight" size={13} color={colors.muted} />
        : opts.selected ? <Icon name="check" size={17} color={colors.ansi4} /> : null}
    </Button>
  );
  const folderRow = (f: Folder, icon: boolean) => row(f.name, () => choose(f.value), {
    icon: icon ? "folder" : undefined,
    path: f.path,
    selected: current() === f.value,
  });
  const search = (main: boolean) => (
    <Input
      testID={main ? "folder-search" : "folder-submenu-search"}
      class="w-full px-4 py-2.5 border-b text-sm"
      style={{
        backgroundColor: "transparent",
        color: colors.foreground,
        borderColor: border(),
        placeholderColor: colors.muted,
      }}
      autoFocus={main || narrow()}
      value={main ? query() : filter()}
      placeholder={main ? "Search folders and environments"
        : panel() === "environments" ? "Search environments" : "Search folders"}
      onChange={(e) => {
        if (main) show(null);
        (main ? query : filter).set(e.value);
      }}
    />
  );
  const results = (main: boolean) => {
    const matches = (text: string) => text.toLowerCase().includes((main ? query() : filter()).trim().toLowerCase());
    const dirs = computed(() => main || panel() === "folders"
      ? folders().all.filter((f) => matches(`${f.name} ${f.path ?? ""}`)) : []);
    const envs = computed(() => main || panel() === "environments" ? s.machines().map((m) => ({
      value: m.is_local ? "" : m.machine_id,
      name: m.is_local ? "Local" : m.name || m.machine_id,
    })).filter((m) => matches(m.name)) : []);
    return (
      <Scroll style={{ maxHeight: 246 }}>
        <View class="flex-col p-1.5">
          <Each of={dirs()} key={(f) => f.value}>
            {(f) => folderRow(f(), main)}
          </Each>
          <Each of={envs()} key={(m) => m.value}>
            {(m) => row(m().name, () => {
              setOpen(false);
              void s.selectMachine(m().value);
            }, { icon: "monitor", selected: (s.selectedMachineId() ?? "") === m().value })}
          </Each>
          <If when={!dirs().length && !envs().length}>
            <Text class="px-2 py-2 text-sm" style={{ color: colors.muted }}>No matches</Text>
          </If>
        </View>
      </Scroll>
    );
  };

  return (
    <Popover
      open={open()}
      onOpenChange={(e) => setOpen(e.open)}
      placement="bottom"
      align="start"
      offset={5}
      popupClass="flex-row items-end gap-0.5"
      popupStyle={{ borderColor: colors.border, backgroundColor: "transparent" }}
      trigger={
        <View
          testID="conversation-folder-select"
          class="flex-row items-center gap-1.5 px-2 h-7 rounded-lg"
          hoverStyle={{ backgroundColor: colors.hover }}
          style={{ backgroundColor: open() ? colors.hover : "transparent" }}
          accessibilityLabel="Choose folder or environment"
        >
          <Icon name="folder" size={15} color={colors.foreground} />
          <Text numberOfLines={1} class="text-sm" style={{ maxWidth: 160, color: colors.foreground }}>{label()}</Text>
          <Icon name="chevronDown" size={13} color={colors.muted} />
        </View>
      }
    >
      <If when={!panel() || !narrow()}>
        <View testID="folder-menu" class="flex-col rounded-2xl border" style={card(300)}>
          {search(true)}
          <If when={Boolean(query().trim())} else={
            <View class="flex-col p-1.5">
              <Text class="px-2 py-1 text-sm" style={{ color: colors.muted }}>Recent</Text>
              {row("Start from scratch", () => choose(""), {
                icon: "squarePen", selected: !current(), id: "folder-clear",
              })}
              <Each of={folders().recent} key={(f) => f.value}>
                {(f) => folderRow(f(), true)}
              </Each>
              <View class="border-t mx-2 my-1" style={{ borderColor: border() }} />
              {row("Folders", () => show("folders"), {
                icon: "folder", submenu: "folders", id: "folder-list",
              })}
              {row("Environments", () => show("environments"), {
                icon: "layers", submenu: "environments", id: "folder-environments",
              })}
              {pickFolder ? row("Open a folder", openFolder, { icon: "folder", id: "folder-open" }) : null}
            </View>
          }>{results(true)}</If>
        </View>
      </If>
      <If when={Boolean(panel())}>
        <View testID="folder-submenu" class="flex-col rounded-2xl border" style={card(280)}>
          <If when={narrow()}>{row("Back", () => show(null), { icon: "chevronLeft" })}</If>
          {search(false)}
          {results(false)}
          <If when={Boolean(pickFolder) && panel() === "folders"}>
            <View class="mx-2 py-1 border-t" style={{ borderColor: border() }}>
              {row("Open a folder", openFolder, { id: "folder-list-open" })}
            </View>
          </If>
        </View>
      </If>
    </Popover>
  );
}
