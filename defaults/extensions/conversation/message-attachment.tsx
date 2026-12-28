import { signal, Text } from "nsh";
import { call, onCleanup, theme } from "ewe";
import { Icon, Image, View } from "ewe/ui";
import type { ChatAttachment } from "./types";

interface Thumbnail {
  src: string;
  width: number;
  height: number;
}

function fileName(attachment: ChatAttachment) {
  return (attachment.name || attachment.path || "").split(/[\\/]/).pop() || "attachment";
}

export function isImageAttachment(attachment: ChatAttachment) {
  const mime = attachment.mime_type?.split(";")[0].trim().toLowerCase();
  if (mime && mime !== "application/octet-stream" && mime !== "binary/octet-stream") {
    return mime.startsWith("image/");
  }
  return /\.(png|apng|jpe?g|jfif|gif|webp|bmp|avif|heic|heif|svgz?|tiff?|ico|jxl)$/i.test(
    fileName(attachment),
  );
}

export function MessageAttachment(props: {
  conversationId: string;
  messageId: string;
  index: number;
  attachment: ChatAttachment;
}) {
  const colors = theme();
  const { conversationId, messageId, index, attachment } = props;
  const testID = `message-attachment-${messageId}-${index}`;
  if (!isImageAttachment(attachment)) {
    return (
      <View
        testID={testID}
        class="flex-row items-center gap-1.5 rounded-lg border px-2 py-1"
        style={{ backgroundColor: colors.surface, borderColor: colors.border }}
      >
        <Icon name="fileText" size={12} color={colors.accent} />
        <Text class="text-xs" style={{ color: colors.muted }}>
          {fileName(props.attachment)}
        </Text>
      </View>
    );
  }

  // Load once per keyed attachment. Undefined is pending; null is unavailable.
  const thumbnail = signal<Thumbnail | null | undefined>(undefined);
  let disposed = false;
  onCleanup(() => {
    disposed = true;
  });
  void call<Thumbnail | null>("v1.agent.attachment.thumbnail", {
    conversationId,
    messageId,
    attachmentIndex: index,
  })
    .catch(() => null) // Older hosts lack this method.
    .then((result) => {
      if (!disposed) thumbnail.set(result);
    });

  return (
    <View testID={testID}>
      <If when={thumbnail() === null}>
        <Icon name="alertCircle" size={16} color={colors.muted} />
      </If>
      <If when={Boolean(thumbnail())}>
        <Image
          src={thumbnail()?.src ?? ""}
          style={{
            width: thumbnail()?.width,
            height: thumbnail()?.height,
            objectFit: "contain",
            tintColor: undefined, // Clear ewe/ui Image’s default icon tint.
          }}
          onError={() => thumbnail.set(null)}
        />
      </If>
    </View>
  );
}
