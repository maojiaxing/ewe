import { split } from "nsh";
import { Popover as NshPopover } from "nsh/base";
import { theme } from "../theme";

export type PopoverPlacement = "top" | "bottom" | "left" | "right";
export type PopoverAlign = "start" | "center" | "end";

export interface PopoverProps {
  open?: boolean;
  defaultOpen?: boolean;
  placement?: PopoverPlacement;
  align?: PopoverAlign;
  offset?: number;
  margin?: number;
  closeOnEscape?: boolean;
  closeOnPressOutside?: boolean;
  popupClass?: string;
  popupStyle?: Record<string, any>;
  trigger?: any;
  children?: any;
  onOpenChange?: (open: boolean, reason?: string) => void;
  onOpen?: () => void;
  onClose?: () => void;
  onCancel?: () => void;
  [key: string]: any;
}

/**
 * 主题化浮层弹框：基于 `nsh/base` 原生 `<Popover />`，默认注入 `ewe` 弹层背景色、边框与圆角。
 */
export function Popover(props: PopoverProps) {
  const colors = theme();
  const [local, rest] = split(props, [
    "popupClass",
    "popupStyle",
    "onOpenChange",
    "children",
  ]);

  const handleOpenChange = local.onOpenChange
    ? (eventOrOpen: any, maybeReason?: string) => {
        if (eventOrOpen && typeof eventOrOpen === "object" && "open" in eventOrOpen) {
          local.onOpenChange?.(Boolean(eventOrOpen.open), eventOrOpen.reason);
        } else {
          local.onOpenChange?.(Boolean(eventOrOpen), maybeReason);
        }
      }
    : undefined;

  return (
    <NshPopover
      {...rest}
      onOpenChange={handleOpenChange}
      popupClass={local.popupClass ?? "rounded-xl border p-1.5"}
      popupStyle={{
        backgroundColor: colors.popover,
        borderColor: colors.border,
        ...local.popupStyle,
      }}
    >
      {local.children}
    </NshPopover>
  );
}
