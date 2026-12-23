// Runs in the same function as playwright-injected.js, whose `injected` instance and helpers it
// uses. Selector chunks are the parts between `internal:control=enter-frame`, each for one frame.
const SELECTOR_ERROR = (message) => injected.createStacklessError(message);
const chunksOf = (selector) => {
  const parsed = injected.parseSelector(selector);
  const isControl = (part, body) => part.name === "internal:control" && part.body === body;
  const visitNested = (parts) => {
    for (const part of parts) {
      if (!part.body || !part.body.parsed) continue;
      for (const inner of part.body.parsed.parts) {
        if (isControl(inner, "enter-frame"))
          throw SELECTOR_ERROR(`Frame locators are not allowed inside composite locators, while querying "${injected.utils.asLocator("javascript", selector)}"`);
        if (isControl(inner, "any-frame"))
          throw SELECTOR_ERROR(`frameLocator() is not allowed inside composite locators, while querying "${injected.utils.asLocator("javascript", selector)}"`);
      }
      visitNested(part.body.parsed.parts);
    }
  };
  visitNested(parsed.parts);
  const chunks = [];
  let chunk = { parts: [] };
  let start = 0;
  for (let i = 0; i < parsed.parts.length; ++i) {
    const part = parsed.parts[i];
    if (isControl(part, "any-frame"))
      throw SELECTOR_ERROR(`"${part.body}" is not supported, while parsing selector ${selector}`);
    if (isControl(part, "enter-frame")) {
      if (!chunk.parts.length) throw SELECTOR_ERROR("Selector cannot start with entering frame, select the iframe first");
      chunks.push(chunk);
      chunk = { parts: [] };
      start = i + 1;
      continue;
    }
    if (parsed.capture === i) chunk.capture = i - start;
    chunk.parts.push(part);
  }
  if (!chunk.parts.length) throw SELECTOR_ERROR(`Selector cannot end with entering frame, while parsing selector ${selector}`);
  chunks.push(chunk);
  if (typeof parsed.capture === "number" && typeof chunks[chunks.length - 1].capture !== "number")
    throw SELECTOR_ERROR("Can not capture the selector before diving into the frame. Only use * after the last frame has been selected");
  return chunks;
};
const matching = (selector, index, strict) => {
  const parsed = chunksOf(selector)[index];
  const elements = injected.querySelectorAll(parsed, document);
  injected.checkDeprecatedSelectorUsage(parsed, elements);
  if (strict && elements.length > 1) throw injected.strictModeViolationError(parsed, elements);
  return elements;
};
return {
  injected,
  // Which frame each chunk starts in, when an `aria-ref` names it, and whether it reads page objects.
  plan(selector) {
    let chunks;
    try {
      chunks = chunksOf(selector);
    } catch (error) {
      return { error: error.message };
    }
    const usesMain = (parts) => parts.some((part) => part.name === "_react" || part.name === "_vue" || (part.body && part.body.parsed && usesMain(part.body.parsed.parts)));
    return {
      chunks: chunks.map(({ parts }) => {
        const jump = parts[0].name === "aria-ref" ? /^f(\d+)e\d+$/.exec(parts[0].body) : null;
        return { frame: jump ? Number(jump[1]) : null, main: usesMain(parts) };
      }),
    };
  },
  count: (selector, index) => matching(selector, index, false).length,
  first: (selector, index, strict) => matching(selector, index, strict)[0] ?? null,
  marked(selector, index, strict) {
    const elements = matching(selector, index, strict);
    injected.markTargetElements(new Set(elements));
    return elements[0] ?? null;
  },
  iframe(selector, index, strict, nth) {
    const elements = matching(selector, index, strict);
    for (const element of elements) {
      if (element.nodeName !== "IFRAME" && element.nodeName !== "FRAME")
        throw SELECTOR_ERROR(`Selector "${stringifySelector(chunksOf(selector)[index])}" resolved to ${injected.previewNode(element)}, <iframe> was expected`);
    }
    return elements[nth] ?? null;
  },
  isVisible: (element) => injected.utils.isElementVisible(element),
  aria(selector, index, options) {
    const elements = matching(selector, index, false);
    return elements.length ? injected.ariaSnapshotJSON(elements[0], options) : null;
  },
  renderAria: (json) => renderAriaSnapshotAsYaml(json),
};
