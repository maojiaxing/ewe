import { mount } from "nsh";
import { theme } from "ewe";
import { View } from "ewe/ui";

function RightSidebarMod() {
  const colors = theme();

  return (
    <View
      class="flex-1 flex-col border-l"
      style={{
        backgroundColor: colors.chrome,
        borderColor: colors.border,
      }}
    />
  );
}

mount(RightSidebarMod);
