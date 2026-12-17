import { View } from "nsh";
import { theme } from "ewe";
import { withAlpha } from "./types";

export interface SpinnerProps {
  size?: number;
  color?: string;
}

/** Native NSH `spin` keyframe spinner: works on Web, macOS and Windows. */
export function Spinner(props: SpinnerProps) {
  const colors = theme();
  const size = () => props.size ?? 14;
  const color = () => props.color ?? colors.accent;

  return (
    <View
      style={{
        width: size(),
        height: size(),
        borderRadius: size() / 2,
        borderWidth: 2,
        borderColor: withAlpha(color(), 0.25),
        borderTopColor: color(),
        animationName: "spin",
        animationDuration: "0.8s",
        animationTimingFunction: "linear",
        animationIterationCount: "infinite",
        animationFrameRate: 30,
      }}
    />
  );
}
