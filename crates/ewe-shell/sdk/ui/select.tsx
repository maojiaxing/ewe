import { split, Text } from "nsh";
import { Select as NshSelect } from "nsh/base";
import { theme } from "../theme";
import { Icon } from "./icon";
import { View } from "./primitives";

export interface SelectItem {
  value: string;
  title: string;
  disabled?: boolean;
  group?: string;
}

export interface SelectProps {
  items: SelectItem[];
  value?: string | null;
  defaultValue?: string;
  placeholder?: string;
  searchable?: boolean;
  searchPlaceholder?: string;
  cleanable?: boolean;
  disabled?: boolean;
  trigger?: any;
  class?: string;
  className?: string;
  style?: Record<string, any>;
  popupStyle?: Record<string, any>;
  onChange?: (value: string | null) => void;
  [key: string]: any;
}

/**
 * 主题化下拉选择框：基于 `nsh/base` 原生 `<Select />`，内置默认触发器与浮层主题色。
 */
export function Select(props: SelectProps) {
  const colors = theme();
  const [local, rest] = split(props, [
    "class",
    "className",
    "style",
    "popupStyle",
    "trigger",
    "onChange",
  ]);

  const handleChange = local.onChange
    ? (event: any) => {
        const raw = event && typeof event === "object" ? (event.value ?? null) : event;
        local.onChange?.(raw == null ? null : String(raw));
      }
    : undefined;

  const selectedLabel = () => {
    const val = props.value;
    const list = Array.isArray(props.items) ? props.items : [];
    const matched = list.find((item) => item.value === (val ?? ""));
    return matched?.title || props.placeholder || "Select";
  };

  const defaultTrigger = (
    <View
      class={local.class ?? local.className ?? "flex-row items-center gap-1.5 px-2 py-1 rounded-md"}
      style={{
        backgroundColor: "transparent",
        ...local.style,
      }}
    >
      <Text
        class="text-xs"
        style={{
          color: props.value ? colors.foreground : colors.muted,
        }}
      >
        {selectedLabel()}
      </Text>
      <Icon name="chevronDown" size={13} color={colors.dim} />
    </View>
  );

  return (
    <NshSelect
      {...rest}
      onChange={handleChange}
      trigger={local.trigger ?? defaultTrigger}
      popupClass="rounded-lg border p-1"
      popupStyle={{
        width: 240,
        backgroundColor: colors.popover,
        borderColor: colors.border,
        ...local.popupStyle,
      }}
      itemClass="px-2.5 py-1.5 rounded-md"
      itemStyle={{
        color: colors.foreground,
        fontSize: 13,
      }}
    />
  );
}
