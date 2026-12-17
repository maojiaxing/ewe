import { Image as NshImage, split, View as NshView } from "nsh";
import { theme } from "../theme";

// Keep NSH's animation handles and effect cleanup semantics intact.
export { Animated, createMotion, Easing, effect } from "nsh";

export type ViewTone = "transparent" | "background" | "surface";
export type ViewProps = import("nsh").ViewProps & { tone?: ViewTone };
export type ImageProps = import("nsh").ImageProps;

/** Layout stays transparent unless a theme background is requested. */
export function View(props: ViewProps) {
  const colors = theme();
  const [local, rest] = split(props, ["tone", "style", "children"]);
  const themedStyle = () => {
    const tone = local.tone;
    if (!tone || tone === "transparent") return local.style;
    return [{ backgroundColor: colors[tone] }, local.style];
  };
  return (
    <NshView {...rest} style={themedStyle()}>
      {local.children}
    </NshView>
  );
}

/** Use the theme's icon tint unless the caller supplies its own. */
export function Image(props: ImageProps) {
  const colors = theme();
  const [local, rest] = split(props, ["style"]);
  return <NshImage {...rest} style={[{ tintColor: colors.muted }, local.style]} />;
}
