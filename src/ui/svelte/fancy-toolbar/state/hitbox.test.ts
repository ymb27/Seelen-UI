import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  hasVisibleColor,
  hasVisiblePaint,
  type HitboxElementLike,
  type HitboxStyleLike,
  shouldAllowToolbarMouseEvent,
} from "./hitbox.ts";

class MockElement implements HitboxElementLike {
  readonly classes: Set<string>;
  parentElement: MockElement | null = null;
  readonly children: MockElement[] = [];
  readonly ownerDocument: { body: MockElement; documentElement: MockElement };
  style: HitboxStyleLike;
  beforeStyle: HitboxStyleLike;
  afterStyle: HitboxStyleLike;

  constructor(
    ownerDocument: { body: MockElement; documentElement: MockElement },
    classes: string[] = [],
    styles: {
      base?: HitboxStyleLike;
      before?: HitboxStyleLike;
      after?: HitboxStyleLike;
    } = {},
  ) {
    this.ownerDocument = ownerDocument;
    this.classes = new Set(classes);
    this.style = styles.base ?? {};
    this.beforeStyle = styles.before ?? { content: "none" };
    this.afterStyle = styles.after ?? { content: "none" };
  }

  appendChild(child: MockElement): MockElement {
    child.parentElement = this;
    this.children.push(child);
    return child;
  }

  matches(selector: string): boolean {
    return selector
      .split(",")
      .map((part) => part.trim())
      .some((part) => part.startsWith(".") && this.classes.has(part.slice(1)));
  }

  closest(selector: string): MockElement | null {
    if (this.matches(selector)) return this;
    return this.parentElement?.closest(selector) ?? null;
  }

  querySelector(selector: string): { children: MockElement[] } | null {
    for (const child of this.children) {
      if (child.matches(selector)) return child;
      const found = child.querySelector(selector);
      if (found) return found;
    }
    return null;
  }
}

function createToolbarDom(styles: {
  bar?: HitboxStyleLike;
  barBefore?: HitboxStyleLike;
  left?: HitboxStyleLike;
  bgLayer?: HitboxStyleLike;
} = {}) {
  const doc = {} as { body: MockElement; documentElement: MockElement };
  const html = new MockElement(doc);
  const body = new MockElement(doc);
  doc.documentElement = html;
  doc.body = body;
  html.appendChild(body);

  const root = body.appendChild(new MockElement(doc));
  const bar = root.appendChild(
    new MockElement(doc, ["ft-bar"], {
      base: styles.bar,
      before: styles.barBefore,
    }),
  );
  const corner = bar.appendChild(new MockElement(doc, ["ft-corner-button"]));
  const bgLayers = bar.appendChild(new MockElement(doc, ["bg-layers"]));
  const bgLayer1 = bgLayers.appendChild(new MockElement(doc, ["bg-layer"], { base: styles.bgLayer }));
  const left = bar.appendChild(new MockElement(doc, ["ft-bar-container", "ft-bar-left"], { base: styles.left }));
  const item = left.appendChild(new MockElement(doc, ["ft-bar-item"]));
  const itemText = item.appendChild(new MockElement(doc, ["ft-bar-item-content"]));
  const separator = left.appendChild(new MockElement(doc, ["ft-bar-separator"]));

  const getComputedStyle = (el: HitboxElementLike, pseudo?: string | null): HitboxStyleLike => {
    const mock = el as MockElement;
    if (pseudo === "::before") return mock.beforeStyle;
    if (pseudo === "::after") return mock.afterStyle;
    return mock.style;
  };

  return { doc, html, body, root, bar, corner, bgLayers, bgLayer1, left, item, itemText, separator, getComputedStyle };
}

describe("hasVisibleColor", () => {
  it("treats zero-alpha and empty colors as transparent", () => {
    for (
      const color of [
        "",
        "transparent",
        "rgba(0, 0, 0, 0)",
        "rgba(24, 37, 48, 0.0)",
        "rgb(24 37 48 / 0)",
        "rgb(24 37 48 / 0%)",
        "oklch(0.2 0.01 250 / 0)",
        "color(srgb 0 0 0 / 0)",
        "#0000",
        "#00000000",
      ]
    ) {
      assert.equal(hasVisibleColor(color), false, `expected transparent: ${color}`);
    }
  });

  it("treats opaque and translucent colors as visible", () => {
    for (
      const color of [
        "rgb(24, 37, 48)",
        "rgba(24, 37, 48, 0.9)",
        "rgb(24 37 48 / 15%)",
        "oklch(0.2 0.01 250 / 0.9)",
        "oklch(0.2 0.01 250)",
        "color(srgb 1 1 1 / 0.2)",
        "#112233",
        "#11223380",
        "#abc",
      ]
    ) {
      assert.equal(hasVisibleColor(color), true, `expected visible: ${color}`);
    }
  });
});

describe("hasVisiblePaint", () => {
  it("returns false when hidden via display, visibility, or opacity", () => {
    assert.equal(hasVisiblePaint({ display: "none", backgroundColor: "rgb(0, 0, 0)" }), false);
    assert.equal(hasVisiblePaint({ visibility: "hidden", backgroundColor: "rgb(0, 0, 0)" }), false);
    assert.equal(hasVisiblePaint({ opacity: "0", backgroundColor: "rgb(0, 0, 0)" }), false);
  });

  it("detects backdropFilter, backgroundImage, and visible borders", () => {
    assert.equal(hasVisiblePaint({ backgroundColor: "rgba(0, 0, 0, 0)", backdropFilter: "blur(12px)" }), true);
    assert.equal(
      hasVisiblePaint({ backgroundColor: "rgba(0, 0, 0, 0)", backgroundImage: "linear-gradient(#fff, #000)" }),
      true,
    );
    assert.equal(
      hasVisiblePaint({
        backgroundColor: "rgba(0, 0, 0, 0)",
        borderBottomStyle: "solid",
        borderBottomWidth: "1px",
        borderBottomColor: "rgba(255, 255, 255, 0.2)",
      }),
      true,
    );
    assert.equal(
      hasVisiblePaint({
        backgroundColor: "rgba(0, 0, 0, 0)",
        borderBottomStyle: "solid",
        borderBottomWidth: "1px",
        borderBottomColor: "rgba(255, 255, 255, 0)",
      }),
      false,
    );
  });
});

describe("shouldAllowToolbarMouseEvent", () => {
  it("passes clicks through transparent gaps in floating-pill themes while keeping items interactive", () => {
    const dom = createToolbarDom({
      bar: { backgroundColor: "rgba(0, 0, 0, 0)", backgroundImage: "none", backdropFilter: "none" },
      barBefore: { content: "none" },
      left: { backgroundColor: "rgba(0, 0, 0, 0)" },
      bgLayer: { backgroundColor: "rgba(0, 0, 0, 0)" },
    });
    const ctx = { hiddenByAutohide: false, isDraggingItem: false, getComputedStyle: dom.getComputedStyle };

    assert.equal(shouldAllowToolbarMouseEvent(dom.left, ctx), false);
    assert.equal(shouldAllowToolbarMouseEvent(dom.bar, ctx), false);
    assert.equal(shouldAllowToolbarMouseEvent(dom.bgLayer1, ctx), false);
    assert.equal(shouldAllowToolbarMouseEvent(dom.root, ctx), false);
    assert.equal(shouldAllowToolbarMouseEvent(dom.body, ctx), false);

    assert.equal(shouldAllowToolbarMouseEvent(dom.item, ctx), true);
    assert.equal(shouldAllowToolbarMouseEvent(dom.itemText, ctx), true);
    assert.equal(shouldAllowToolbarMouseEvent(dom.corner, ctx), true);
    assert.equal(shouldAllowToolbarMouseEvent(dom.separator, ctx), true);
  });

  it("keeps empty bar space interactive for solid default themes", () => {
    const dom = createToolbarDom({
      bar: { backgroundColor: "oklch(0.2 0 0 / 0.9)" },
    });
    const ctx = { hiddenByAutohide: false, isDraggingItem: false, getComputedStyle: dom.getComputedStyle };

    assert.equal(shouldAllowToolbarMouseEvent(dom.left, ctx), true);
    assert.equal(shouldAllowToolbarMouseEvent(dom.bar, ctx), true);
    assert.equal(shouldAllowToolbarMouseEvent(dom.root, ctx), false);
  });

  it("detects visible .ft-bar::before surface (e.g. Floating bar themes) and ignores transparent ones", () => {
    const paintedDom = createToolbarDom({
      bar: { backgroundColor: "rgba(0, 0, 0, 0)" },
      barBefore: { content: '""', backgroundColor: "rgba(24, 37, 48, 0.85)" },
    });
    assert.equal(
      shouldAllowToolbarMouseEvent(paintedDom.left, {
        hiddenByAutohide: false,
        isDraggingItem: false,
        getComputedStyle: paintedDom.getComputedStyle,
      }),
      true,
    );

    const transparentBeforeDom = createToolbarDom({
      bar: { backgroundColor: "rgba(0, 0, 0, 0)" },
      barBefore: { content: '""', backgroundColor: "rgba(0, 0, 0, 0)" },
    });
    assert.equal(
      shouldAllowToolbarMouseEvent(transparentBeforeDom.left, {
        hiddenByAutohide: false,
        isDraggingItem: false,
        getComputedStyle: transparentBeforeDom.getComputedStyle,
      }),
      false,
    );
  });

  it("detects painted group containers and BackgroundByLayers layers", () => {
    const groupPillDom = createToolbarDom({
      bar: { backgroundColor: "rgba(0, 0, 0, 0)" },
      left: { backgroundColor: "rgba(24, 37, 48, 0.8)" },
    });
    const groupCtx = {
      hiddenByAutohide: false,
      isDraggingItem: false,
      getComputedStyle: groupPillDom.getComputedStyle,
    };
    assert.equal(shouldAllowToolbarMouseEvent(groupPillDom.left, groupCtx), true);
    assert.equal(shouldAllowToolbarMouseEvent(groupPillDom.bar, groupCtx), false);

    const bgLayerDom = createToolbarDom({
      bar: { backgroundColor: "rgba(0, 0, 0, 0)" },
      bgLayer: { backgroundColor: "rgba(18, 22, 28, 0.7)" },
    });
    assert.equal(
      shouldAllowToolbarMouseEvent(bgLayerDom.left, {
        hiddenByAutohide: false,
        isDraggingItem: false,
        getComputedStyle: bgLayerDom.getComputedStyle,
      }),
      true,
    );
  });

  it("respects hiddenByAutohide and isDraggingItem overrides", () => {
    const dom = createToolbarDom({
      bar: { backgroundColor: "rgba(0, 0, 0, 0)" },
    });

    assert.equal(
      shouldAllowToolbarMouseEvent(dom.item, {
        hiddenByAutohide: true,
        isDraggingItem: false,
        getComputedStyle: dom.getComputedStyle,
      }),
      false,
    );

    assert.equal(
      shouldAllowToolbarMouseEvent(dom.left, {
        hiddenByAutohide: false,
        isDraggingItem: true,
        getComputedStyle: dom.getComputedStyle,
      }),
      true,
    );
    assert.equal(
      shouldAllowToolbarMouseEvent(dom.body, {
        hiddenByAutohide: false,
        isDraggingItem: true,
        getComputedStyle: dom.getComputedStyle,
      }),
      false,
    );
  });
});
