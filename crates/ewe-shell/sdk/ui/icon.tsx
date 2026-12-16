import { Image } from "nsh";
import { theme } from "../theme";

const SVG_NS = 'xmlns="http://www.w3.org/2000/svg"';

function strokeSvg(body: string, strokeWidth = 1.8, viewBox = "0 0 24 24"): string {
  const xml = `<svg ${SVG_NS} width="24" height="24" viewBox="${viewBox}" fill="none" stroke="#ffffff" stroke-width="${strokeWidth}" stroke-linecap="round" stroke-linejoin="round">${body}</svg>`;
  return `data:image/svg+xml,${encodeURIComponent(xml)}`;
}

function fillSvg(body: string, viewBox = "0 0 24 24"): string {
  const xml = `<svg ${SVG_NS} width="24" height="24" viewBox="${viewBox}" fill="#ffffff">${body}</svg>`;
  return `data:image/svg+xml,${encodeURIComponent(xml)}`;
}

export const ICON_DATA_URIS = {
  menu: strokeSvg(
    '<line x1="4" y1="7" x2="20" y2="7"/><line x1="4" y1="12" x2="20" y2="12"/><line x1="4" y1="17" x2="20" y2="17"/>',
    1.8,
  ),
  sidebar: strokeSvg(
    '<rect x="3" y="4" width="18" height="16" rx="2.5"/><line x1="9" y1="4" x2="9" y2="20"/>',
    1.75,
  ),
  panelRight: strokeSvg(
    '<rect x="3" y="4" width="18" height="16" rx="2.5"/><line x1="15" y1="4" x2="15" y2="20"/>',
    1.75,
  ),
  list: strokeSvg(
    '<line x1="9" y1="6" x2="20" y2="6"/><line x1="9" y1="12" x2="20" y2="12"/><line x1="9" y1="18" x2="20" y2="18"/><line x1="4" y1="6" x2="4.01" y2="6"/><line x1="4" y1="12" x2="4.01" y2="12"/><line x1="4" y1="18" x2="4.01" y2="18"/>',
    1.8,
  ),
  back: strokeSvg('<polyline points="15 18 9 12 15 6"/>', 1.8),
  forward: strokeSvg('<polyline points="9 18 15 12 9 6"/>', 1.8),
  chatMode: strokeSvg(
    '<path d="M21 11.5a8.38 8.38 0 0 1-.9 3.8 8.5 8.5 0 0 1-7.6 4.7 8.38 8.38 0 0 1-3.8-.9L3 21l1.9-5.7a8.38 8.38 0 0 1-.9-3.8 8.5 8.5 0 0 1 4.7-7.6 8.38 8.38 0 0 1 3.8-.9h.5a8.48 8.48 0 0 1 8 8v.5z"/>',
    1.8,
  ),
  codeMode: strokeSvg(
    '<polyline points="8 6 2 12 8 18"/><polyline points="16 6 22 12 16 18"/><line x1="14" y1="4" x2="10" y2="20"/>',
    1.8,
  ),
  plus: strokeSvg('<line x1="12" y1="5" x2="12" y2="19"/><line x1="5" y1="12" x2="19" y2="12"/>', 1.9),
  search: strokeSvg('<circle cx="11" cy="11" r="7"/><line x1="20" y1="20" x2="16.2" y2="16.2"/>', 1.8),
  projects: strokeSvg(
    '<rect x="3" y="7" width="18" height="13" rx="2"/><path d="M5 7V5a1 1 0 0 1 1-1h12a1 1 0 0 1 1 1v2"/><line x1="9" y1="12" x2="15" y2="12"/>',
    1.8,
  ),
  artifacts: strokeSvg(
    '<rect x="8" y="4" width="12" height="14" rx="2"/><path d="M16 18v2a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V10a2 2 0 0 1 2-2h2"/>',
    1.8,
  ),
  scheduled: strokeSvg('<circle cx="12" cy="12" r="9"/><polyline points="12 7 12 12 15.5 14"/>', 1.8),
  plugins: strokeSvg(
    '<path d="M12 22v-5"/><path d="M9 8V2"/><path d="M15 8V2"/><path d="M18 8v4a6 6 0 0 1-12 0V8z"/>',
    1.8,
  ),
  chevronDown: strokeSvg('<polyline points="6 9 12 15 18 9"/>', 2.0),
  chevronRight: strokeSvg('<polyline points="9 6 15 12 9 18"/>', 2.0),
  arrowUp: strokeSvg('<line x1="12" y1="19" x2="12" y2="5"/><polyline points="6 11 12 5 18 11"/>', 2.2),
  arrowDown: strokeSvg('<line x1="12" y1="5" x2="12" y2="19"/><polyline points="6 13 12 19 18 13"/>', 2.0),
  stop: fillSvg('<rect x="5" y="5" width="14" height="14" rx="2.5"/>'),
  close: strokeSvg('<line x1="6" y1="6" x2="18" y2="18"/><line x1="18" y1="6" x2="6" y2="18"/>', 1.8),
  dots: fillSvg('<circle cx="5" cy="12" r="1.6"/><circle cx="12" cy="12" r="1.6"/><circle cx="19" cy="12" r="1.6"/>'),
  monitor: strokeSvg(
    '<rect x="3" y="4" width="18" height="12" rx="2"/><line x1="8" y1="20" x2="16" y2="20"/><line x1="12" y1="16" x2="12" y2="20"/>',
    1.75,
  ),
  folder: strokeSvg(
    '<path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/>',
    1.75,
  ),
  gitBranch: strokeSvg(
    '<circle cx="6" cy="6" r="2.5"/><circle cx="18" cy="6" r="2.5"/><circle cx="6" cy="18" r="2.5"/><path d="M6 8.5v7"/><path d="M18 8.5a6 6 0 0 1-6 6H6"/>',
    1.75,
  ),
  fileText: strokeSvg(
    '<path d="M14 3H6a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V9z"/><polyline points="14 3 14 9 20 9"/><line x1="8" y1="13" x2="16" y2="13"/><line x1="8" y1="17" x2="13" y2="17"/>',
    1.75,
  ),
  sun: strokeSvg(
    '<circle cx="12" cy="12" r="4"/><line x1="12" y1="2" x2="12" y2="4.5"/><line x1="12" y1="19.5" x2="12" y2="22"/><line x1="4.93" y1="4.93" x2="6.7" y2="6.7"/><line x1="17.3" y1="17.3" x2="19.07" y2="19.07"/><line x1="2" y1="12" x2="4.5" y2="12"/><line x1="19.5" y1="12" x2="22" y2="12"/><line x1="4.93" y1="19.07" x2="6.7" y2="17.3"/><line x1="17.3" y1="6.7" x2="19.07" y2="4.93"/>',
    1.8,
  ),
  moon: strokeSvg('<path d="M21 12.79A9 9 0 1 1 11.21 3 7 7 0 0 0 21 12.79z"/>', 1.8),
  pencil: strokeSvg(
    '<path d="M17 3a2.83 2.83 0 1 1 4 4L7.5 20.5 2 22l1.5-5.5Z"/>',
    1.75,
  ),
  trash: strokeSvg(
    '<polyline points="3 6 5 6 21 6"/><path d="M19 6l-1 14a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2L5 6"/><path d="M10 11v6"/><path d="M14 11v6"/><path d="M9 6V4a1 1 0 0 1 1-1h4a1 1 0 0 1 1 1v2"/>',
    1.75,
  ),
  check: strokeSvg('<polyline points="20 6 9 17 4 12"/>', 2.0),
  info: strokeSvg(
    '<circle cx="12" cy="12" r="9"/><line x1="12" y1="16" x2="12" y2="12"/><line x1="12" y1="8" x2="12.01" y2="8"/>',
    1.8,
  ),
  alertTriangle: strokeSvg(
    '<path d="M10.29 3.86 1.82 18a2 2 0 0 0 1.71 3h16.94a2 2 0 0 0 1.71-3L13.71 3.86a2 2 0 0 0-3.42 0z"/><line x1="12" y1="9" x2="12" y2="13"/><line x1="12" y1="17" x2="12.01" y2="17"/>',
    1.8,
  ),
  alertCircle: strokeSvg(
    '<circle cx="12" cy="12" r="9"/><line x1="12" y1="8" x2="12" y2="12"/><line x1="12" y1="16" x2="12.01" y2="16"/>',
    1.8,
  ),
  spark: strokeSvg(
    '<line x1="16" y1="3" x2="16" y2="11.5"/><line x1="16" y1="20.5" x2="16" y2="29"/><line x1="3" y1="16" x2="11.5" y2="16"/><line x1="20.5" y1="16" x2="29" y2="16"/><line x1="6.8" y1="6.8" x2="12.8" y2="12.8"/><line x1="19.2" y1="19.2" x2="25.2" y2="25.2"/><line x1="25.2" y1="6.8" x2="19.2" y2="12.8"/><line x1="12.8" y1="19.2" x2="6.8" y2="25.2"/><line x1="10.2" y1="4.4" x2="13.8" y2="12"/><line x1="18.2" y1="20" x2="21.8" y2="27.6"/><line x1="4.4" y1="21.8" x2="12" y2="18.2"/><line x1="20" y1="13.8" x2="27.6" y2="10.2"/>',
    2.3,
    "0 0 32 32",
  ),
} as const;

export type IconName = keyof typeof ICON_DATA_URIS;

export interface IconProps {
  name: IconName;
  size?: number;
  color?: string;
  style?: Record<string, any>;
}

/**
 * 矢量 SVG 图标组件（与 Web 端共享同一套路径），通过 NSH 原生 `<Image>` + `tintColor` 精确按像素尺寸渲染。
 */
export function Icon(props: IconProps) {
  const colors = theme();
  const pxSize = () => props.size ?? 16;

  return (
    <Image
      src={ICON_DATA_URIS[props.name]}
      style={{
        width: pxSize(),
        height: pxSize(),
        tintColor: props.color ?? colors.muted,
        ...props.style,
      }}
    />
  );
}
