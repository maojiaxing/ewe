import { View } from "./primitives";
import { workspace } from "../workspace";

export interface TitleBarRegionProps {
  inset?: "left" | "right" | "both" | "none";
  class?: string;
  style?: Record<string, any>;
  testID?: string;
  children?: any;
}

export function TitleBarRegion(props: TitleBarRegionProps) {
  const left = () => props.inset !== "right" && props.inset !== "none";
  const right = () => props.inset !== "left" && props.inset !== "none";
  return (
    <View
      testID={props.testID}
      class={props.class ? `flex-row items-center ${props.class}` : "flex-row items-center"}
      desktop={{ windowDrag: true }}
      style={{
        height: 40,
        paddingLeft: left() ? (workspace.chrome()?.chromeInsetLeft ?? 0) : 0,
        paddingRight: right() ? (workspace.chrome()?.chromeInsetRight ?? 0) : 0,
        ...props.style,
      }}
    >
      {props.children}
    </View>
  );
}
