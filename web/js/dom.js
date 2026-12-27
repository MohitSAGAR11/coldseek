// Strings become text nodes, never markup. Titles, abstracts and error messages
// come from outside, and this is the only way the page creates elements.

export const byId = (id) => document.getElementById(id);

export function el(tag, props = {}, ...children) {
  const node = document.createElement(tag);
  for (const [name, value] of Object.entries(props)) {
    if (name === "class") node.className = value;
    else if (name === "style") Object.assign(node.style, value);
    else node.setAttribute(name, value);
  }
  node.append(...children.filter((c) => c !== null));
  return node;
}

/** Before a focused button goes away. Otherwise the keyboard would start over at the top of the page. */
export function handOverFocus(node) {
  if (node.contains(document.activeElement)) byId("papers").focus({ preventScroll: true });
}

/** Shows text in an element that is hidden while it has none. */
export function setMessage(node, text) {
  node.textContent = text ?? "";
  node.hidden = !text;
}
