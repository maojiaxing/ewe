import { Animated, createMotion, Easing, effect, View } from "nsh";
import { theme } from "ewe";
import { Icon } from "ewe/ui";

export interface SpinnerProps {
  size?: number;
  color?: string;
}

/** Smooth native-driven spark spinner built from Ewe SDK primitives. */
export function Spinner(props: SpinnerProps) {
  const colors = theme();
  const size = () => props.size ?? 14;
  const color = () => props.color ?? colors.accent;
  const motion = createMotion({
    initial: { rotate: 0, scale: 0.82, opacity: 0.78 },
  });
  const animation = Animated.parallel([
    Animated.keyframes(motion.rotate, {
      keyframes: [0, 360],
      duration: 2400,
      easing: Easing.linear,
      iterations: "infinite",
    }),
    Animated.keyframes(motion.scale, {
      keyframes: [0.82, 1.16],
      duration: 950,
      easing: Easing.inOut(Easing.sin),
      iterations: "infinite",
      direction: "alternate",
    }),
    Animated.keyframes(motion.opacity, {
      keyframes: [0.78, 1],
      duration: 950,
      easing: Easing.inOut(Easing.sin),
      iterations: "infinite",
      direction: "alternate",
    }),
  ]);

  effect(() => {
    animation.start();
    return () => animation.stop();
  });

  return (
    <View
      style={{
        width: size(),
        height: size(),
        alignItems: "center",
        justifyContent: "center",
      }}
    >
      <View
        style={{
          width: size(),
          height: size(),
          alignItems: "center",
          justifyContent: "center",
          ...motion.style,
        }}
      >
        <Icon name="spark" size={size()} color={color()} />
      </View>
    </View>
  );
}
