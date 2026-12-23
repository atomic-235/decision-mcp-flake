() => {
  const MAX = 80;
  const vw = window.innerWidth || 1;
  const vh = window.innerHeight || 1;
  const collapse = (s) => (s || "").replace(/\s+/g, " ").trim();
  const styleVisible = (el) => {
    const s = getComputedStyle(el);
    if (s.display === "none" || s.visibility === "hidden" || s.visibility === "collapse") return false;
    return Number(s.opacity) !== 0;
  };
  const rectVisible = (el) => {
    const r = el.getBoundingClientRect();
    return r.width >= 1 && r.height >= 1 && styleVisible(el);
  };
  let modal = null;
  for (const sel of ['dialog[open]', '[role="dialog"][aria-modal="true"]', '[role="alertdialog"]']) {
    for (const el of document.querySelectorAll(sel)) {
      if (rectVisible(el)) { modal = el; break; }
    }
    if (modal) break;
  }
  let seq = window.__dmRefSeq || 0;
  const refFor = (el) => {
    let ref = el.getAttribute("data-dm-ref");
    if (!ref) {
      seq += 1;
      ref = "d" + seq;
      el.setAttribute("data-dm-ref", ref);
      window.__dmRefSeq = seq;
    }
    return ref;
  };
  const roleOf = (el) => {
    const explicit = (el.getAttribute("role") || "").split(" ")[0].toLowerCase();
    if (explicit) return explicit;
    const tag = el.tagName.toLowerCase();
    if (tag === "a") return "link";
    if (tag === "button" || tag === "summary") return "button";
    if (tag === "select") return "combobox";
    if (tag === "textarea") return "textbox";
    if (tag === "input") {
      const type = (el.getAttribute("type") || "text").toLowerCase();
      if (type === "search") return "searchbox";
      if (type === "checkbox") return "checkbox";
      if (type === "radio") return "radio";
      if (type === "submit" || type === "button" || type === "reset") return "button";
      return "textbox";
    }
    if (el.isContentEditable) return "textbox";
    return "button";
  };
  const labelOf = (el) => {
    let label = collapse(el.getAttribute("aria-label"));
    if (!label) {
      const ids = (el.getAttribute("aria-labelledby") || "").split(/\s+/).filter(Boolean);
      label = collapse(ids.map((id) => {
        const node = document.getElementById(id);
        return node ? node.innerText : "";
      }).join(" "));
    }
    if (!label && el.labels && el.labels.length) {
      label = collapse(Array.from(el.labels).map((item) => item.innerText).join(" "));
    }
    if (!label) label = collapse(el.getAttribute("placeholder"));
    if (!label && el.tagName === "INPUT" && ["submit", "button", "reset"].includes((el.getAttribute("type") || "").toLowerCase())) {
      label = collapse(el.value);
    }
    if (!label && el.tagName === "IMG") label = collapse(el.getAttribute("alt"));
    if (!label) label = collapse(el.getAttribute("title"));
    if (!label) label = collapse(el.innerText || el.textContent);
    if (label.length > 80) label = label.slice(0, 80);
    const flags = [];
    if (el.checked) flags.push("checked");
    if (el.getAttribute("aria-pressed") === "true") flags.push("pressed");
    if (el.getAttribute("aria-expanded") === "true") flags.push("expanded");
    if (el.getAttribute("aria-selected") === "true") flags.push("selected");
    if (flags.length) label += " [" + flags.join(", ") + "]";
    return label;
  };
  const selector = [
    "a[href]", "button", "input:not([type=hidden])", "select", "textarea", "summary",
    '[role="button"]', '[role="link"]', '[role="checkbox"]', '[role="radio"]',
    '[role="combobox"]', '[role="textbox"]', '[role="searchbox"]', '[role="menuitem"]',
    '[role="tab"]', '[role="switch"]', '[role="option"]', "[contenteditable=true]",
    '[tabindex]:not([tabindex="-1"])'
  ].join(",");
  const picked = [];
  let order = 0;
  for (const el of document.querySelectorAll(selector)) {
    order += 1;
    if (el.disabled || el.getAttribute("aria-disabled") === "true" || el.getAttribute("aria-hidden") === "true") continue;
    if (!rectVisible(el)) continue;
    if (modal && el !== modal && !modal.contains(el)) continue;
    const r = el.getBoundingClientRect();
    const inView = r.bottom > 0 && r.top < vh && r.right > 0 && r.left < vw;
    const near = r.bottom > -vh && r.top < vh * 2;
    const chrome = Boolean(el.closest('header, nav, footer, [role="banner"], [role="navigation"], [role="contentinfo"]'));
    const bucket = inView ? (chrome ? 1 : 0) : (near ? (chrome ? 3 : 2) : (chrome ? 5 : 4));
    picked.push({ order, bucket, candidate: { ref: refFor(el), role: roleOf(el), label: labelOf(el) } });
  }
  picked.sort((a, b) => (a.bucket - b.bucket) || (a.order - b.order));
  const candidates = picked.slice(0, MAX).map((item) => item.candidate);
  const collectText = (root, viewportOnly) => {
    const lines = [];
    let total = 0;
    const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
    let node;
    while ((node = walker.nextNode())) {
      const parent = node.parentElement;
      if (!parent) continue;
      const tag = parent.tagName.toLowerCase();
      if (["script", "style", "noscript", "template", "svg"].includes(tag)) continue;
      if (parent.getAttribute("aria-hidden") === "true") continue;
      const text = collapse(node.nodeValue || "");
      if (!text) continue;
      if (viewportOnly && modal === null) {
        const r = parent.getBoundingClientRect();
        if (r.width < 1 || r.height < 1) continue;
        if (r.bottom <= 0 || r.top >= vh || r.right <= 0 || r.left >= vw) continue;
      }
      lines.push(text);
      total += text.length + 1;
      if (total > 100000) break;
    }
    return lines.join("\n");
  };
  let text = modal ? collectText(modal, false) : collectText(document.body, true);
  if (!text) text = collectText(document.body, false);
  return {
    url: location.href,
    title: document.title || "",
    text,
    candidates
  };
}
