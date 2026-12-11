export interface HitboxStyleLike {
  display?: string;
  visibility?: string;
  opacity?: string;
  content?: string;
  backgroundColor?: string;
  backgroundImage?: string;
  backdropFilter?: string;
  webkitBackdropFilter?: string;
  borderTopStyle?: string;
  borderTopWidth?: string;
  borderTopColor?: string;
  borderRightStyle?: string;
  borderRightWidth?: string;
  borderRightColor?: string;
  borderBottomStyle?: string;
  borderBottomWidth?: string;
  borderBottomColor?: string;
  borderLeftStyle?: string;
  borderLeftWidth?: string;
  borderLeftColor?: string;
}

export interface HitboxElementLike {
  readonly parentElement: HitboxElementLike | null;
  readonly ownerDocument?: {
    readonly body?: unknown;
    readonly documentElement?: unknown;
  } | null;
  closest(selector: string): HitboxElementLike | null;
  querySelector?(selector: string): { readonly children: Iterable<HitboxElementLike> } | null;
}

export interface ToolbarHitboxContext {
  hiddenByAutohide: boolean;
  isDraggingItem: boolean;
  getComputedStyle?: (element: HitboxElementLike, pseudoElt?: string | null) => HitboxStyleLike;
}

const INTERACTIVE_SELECTOR = ".ft-bar-item, .ft-bar-separator, .ft-corner-button";
const BAR_SELECTOR = ".ft-bar";
const PSEUDO_ELEMENTS = ["::before", "::after"] as const;

export function hasVisibleColor(color: string | undefined | null): boolean {
  if (!color) return false;
  const trimmed = color.trim().toLowerCase();
  if (!trimmed || trimmed === "transparent") return false;

  if (trimmed.startsWith("#")) {
    const hex = trimmed.slice(1);
    if (hex.length === 4) {
      return Number.parseInt(hex.charAt(3), 16) > 0;
    }
    if (hex.length === 8) {
      return Number.parseInt(hex.slice(6, 8), 16) > 0;
    }
    return hex.length === 3 || hex.length === 6;
  }

  const slashIdx = trimmed.lastIndexOf("/");
  if (slashIdx !== -1) {
    const endIdx = trimmed.indexOf(")", slashIdx);
    const alphaRaw = (endIdx === -1 ? trimmed.slice(slashIdx + 1) : trimmed.slice(slashIdx + 1, endIdx)).trim();
    const alpha = Number.parseFloat(alphaRaw);
    return Number.isFinite(alpha) ? alpha > 0 : true;
  }

  if (trimmed.startsWith("rgba(") || trimmed.startsWith("hsla(")) {
    const endIdx = trimmed.lastIndexOf(")");
    const inner = endIdx === -1 ? trimmed.slice(5) : trimmed.slice(5, endIdx);
    const parts = inner.split(",");
    const alphaPart = parts[3];
    if (alphaPart !== undefined) {
      const alpha = Number.parseFloat(alphaPart.trim());
      return Number.isFinite(alpha) ? alpha > 0 : true;
    }
  }

  return true;
}

function isHiddenByStyle(style: HitboxStyleLike): boolean {
  if (style.display === "none" || style.visibility === "hidden") {
    return true;
  }
  if (style.opacity != null && style.opacity !== "") {
    const opacity = Number.parseFloat(style.opacity);
    if (Number.isFinite(opacity) && opacity <= 0) {
      return true;
    }
  }
  return false;
}

function hasVisibleBorderSide(
  borderStyle: string | undefined,
  borderWidth: string | undefined,
  borderColor: string | undefined,
): boolean {
  if (!borderStyle || borderStyle === "none" || borderStyle === "hidden") {
    return false;
  }
  const width = Number.parseFloat(borderWidth ?? "0");
  return Number.isFinite(width) && width > 0 && hasVisibleColor(borderColor);
}

export function hasVisiblePaint(style: HitboxStyleLike): boolean {
  if (isHiddenByStyle(style)) {
    return false;
  }
  if (hasVisibleColor(style.backgroundColor)) {
    return true;
  }
  if (style.backgroundImage && style.backgroundImage !== "none") {
    return true;
  }
  const backdrop = style.backdropFilter || style.webkitBackdropFilter;
  if (backdrop && backdrop !== "none") {
    return true;
  }
  return (
    hasVisibleBorderSide(style.borderTopStyle, style.borderTopWidth, style.borderTopColor) ||
    hasVisibleBorderSide(style.borderRightStyle, style.borderRightWidth, style.borderRightColor) ||
    hasVisibleBorderSide(style.borderBottomStyle, style.borderBottomWidth, style.borderBottomColor) ||
    hasVisibleBorderSide(style.borderLeftStyle, style.borderLeftWidth, style.borderLeftColor)
  );
}

function hasPseudoElementContent(content: string | undefined): boolean {
  if (!content) return false;
  const trimmed = content.trim().toLowerCase();
  return trimmed !== "" && trimmed !== "none" && trimmed !== "normal";
}

function hasElementVisibleSurface(
  element: HitboxElementLike,
  getStyle: (el: HitboxElementLike, pseudoElt?: string | null) => HitboxStyleLike,
): boolean {
  const style = getStyle(element);
  if (isHiddenByStyle(style)) {
    return false;
  }
  if (hasVisiblePaint(style)) {
    return true;
  }
  for (const pseudo of PSEUDO_ELEMENTS) {
    const pseudoStyle = getStyle(element, pseudo);
    if (hasPseudoElementContent(pseudoStyle.content) && hasVisiblePaint(pseudoStyle)) {
      return true;
    }
  }
  return false;
}

function defaultGetComputedStyle(element: HitboxElementLike, pseudoElt?: string | null): HitboxStyleLike {
  if (typeof globalThis.getComputedStyle !== "function") {
    return {};
  }
  return globalThis.getComputedStyle(element as unknown as Element, pseudoElt ?? null);
}

/**
 * Determines whether a toolbar DOM element under the cursor should capture mouse input
 * instead of passing clicks through to windows underneath.
 *
 * Interactive items and corner triggers always capture input. Empty container gaps only
 * capture input when the active theme paints a visible surface (solid/translucent fill,
 * image, backdrop blur, border, pseudo-element bar, or background layer); transparent gaps
 * between floating pills remain click-through.
 */
export function shouldAllowToolbarMouseEvent(
  element: HitboxElementLike | null,
  context: ToolbarHitboxContext,
): boolean {
  if (!element || context.hiddenByAutohide) {
    return false;
  }

  if (context.isDraggingItem) {
    return (
      element !== element.ownerDocument?.body &&
      element !== element.ownerDocument?.documentElement
    );
  }

  if (element.closest(INTERACTIVE_SELECTOR)) {
    return true;
  }

  const bar = element.closest(BAR_SELECTOR);
  if (!bar) {
    return false;
  }

  const getStyle = context.getComputedStyle ?? defaultGetComputedStyle;

  let current: HitboxElementLike | null = element;
  while (current) {
    if (hasElementVisibleSurface(current, getStyle)) {
      return true;
    }
    if (current === bar) {
      break;
    }
    current = current.parentElement;
  }

  const bgLayers = bar.querySelector?.(".bg-layers");
  if (bgLayers) {
    for (const layer of bgLayers.children) {
      if (hasElementVisibleSurface(layer, getStyle)) {
        return true;
      }
    }
  }

  return false;
}
