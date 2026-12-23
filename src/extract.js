"use strict";
async function extract() {
    const MAX_CANDIDATES = 80;
    const MAX_TEXT_CHARS = 100000;
    const CANDIDATE_SELECTOR = [
        "a[href]",
        "button",
        "input:not([type=hidden])",
        "select",
        "textarea",
        "summary",
        '[role="button"]',
        '[role="link"]',
        '[role="checkbox"]',
        '[role="radio"]',
        '[role="combobox"]',
        '[role="textbox"]',
        '[role="searchbox"]',
        '[role="menuitem"]',
        '[role="tab"]',
        '[role="switch"]',
        '[role="option"]',
        "[contenteditable=true]",
        '[tabindex]:not([tabindex="-1"])',
    ].join(",");
    const SKIP_TEXT_TAGS = new Set([
        "script",
        "style",
        "noscript",
        "template",
        "svg",
    ]);
    const CHROME_SELECTOR = 'header, nav, footer, [role="banner"], [role="navigation"], [role="contentinfo"]';
    const normalize = (value) => (value || "").replace(/\s+/g, " ").trim();
    const waitUntil = Date.now() + 5000;
    while ((!document.body || document.readyState === "loading") &&
        Date.now() < waitUntil) {
        await new Promise((resolve) => setTimeout(resolve, 50));
    }
    const root = document.body || document.documentElement;
    const snapshot = {
        url: location.href,
        title: document.title || "",
        text: "",
        candidates: [],
    };
    if (!root)
        return snapshot;
    const viewport = {
        width: window.innerWidth || 1,
        height: window.innerHeight || 1,
    };
    const isVisible = (el) => {
        const style = getComputedStyle(el);
        if (style.display === "none" ||
            style.visibility === "hidden" ||
            style.visibility === "collapse" ||
            Number(style.opacity) === 0) {
            return false;
        }
        const rect = el.getBoundingClientRect();
        return rect.width >= 1 && rect.height >= 1;
    };
    const inViewport = (rect) => rect.bottom > 0 &&
        rect.top < viewport.height &&
        rect.right > 0 &&
        rect.left < viewport.width;
    const modal = Array.from(document.querySelectorAll('dialog[open], [role="dialog"][aria-modal="true"], [role="alertdialog"]')).find(isVisible) || null;
    const roleOf = (el) => {
        const explicit = (el.getAttribute("role") || "")
            .split(" ")[0]
            .toLowerCase();
        if (explicit)
            return explicit;
        const tag = el.tagName.toLowerCase();
        if (tag === "a")
            return "link";
        if (tag === "button" || tag === "summary")
            return "button";
        if (tag === "select")
            return "combobox";
        if (tag === "textarea")
            return "textbox";
        if (tag === "input") {
            const type = (el.getAttribute("type") || "text").toLowerCase();
            if (type === "search")
                return "searchbox";
            if (type === "checkbox")
                return "checkbox";
            if (type === "radio")
                return "radio";
            if (["submit", "button", "reset"].includes(type))
                return "button";
            return "textbox";
        }
        return el.isContentEditable ? "textbox" : "button";
    };
    const nameOf = (el) => {
        const labelledBy = (el.getAttribute("aria-labelledby") || "")
            .split(/\s+/)
            .filter(Boolean)
            .map((id) => {
            const node = document.getElementById(id);
            return node ? node.innerText : "";
        })
            .join(" ");
        const labelText = el.getAttribute("aria-label") ||
            labelledBy ||
            (el.labels
                ? Array.from(el.labels)
                    .map((label) => label.innerText)
                    .join(" ")
                : "") ||
            el.getAttribute("placeholder") ||
            (el.tagName === "INPUT" &&
                ["submit", "button", "reset"].includes((el.getAttribute("type") || "").toLowerCase())
                ? el.value
                : "") ||
            el.getAttribute("alt") ||
            el.getAttribute("title") ||
            el.innerText ||
            el.textContent ||
            "";
        const label = normalize(labelText).slice(0, 80);
        const flags = [];
        if (el.checked)
            flags.push("checked");
        if (el.getAttribute("aria-pressed") === "true")
            flags.push("pressed");
        if (el.getAttribute("aria-expanded") === "true")
            flags.push("expanded");
        if (el.getAttribute("aria-selected") === "true")
            flags.push("selected");
        return flags.length ? `${label} [${flags.join(", ")}]` : label;
    };
    const refFor = (el) => {
        let ref = el.getAttribute("data-dm-ref");
        if (!ref) {
            window.__dmRefSeq = (window.__dmRefSeq || 0) + 1;
            ref = `d${window.__dmRefSeq}`;
            el.setAttribute("data-dm-ref", ref);
        }
        return ref;
    };
    const priorityOf = (el) => {
        const rect = el.getBoundingClientRect();
        const chrome = Boolean(el.closest(CHROME_SELECTOR));
        if (inViewport(rect))
            return chrome ? 1 : 0;
        const near = rect.bottom > -viewport.height && rect.top < viewport.height * 2;
        if (near)
            return chrome ? 3 : 2;
        return chrome ? 5 : 4;
    };
    let order = 0;
    snapshot.candidates = Array.from(root.querySelectorAll(CANDIDATE_SELECTOR))
        .filter((el) => {
        if (el.disabled ||
            el.getAttribute("aria-disabled") === "true" ||
            el.getAttribute("aria-hidden") === "true" ||
            !isVisible(el)) {
            return false;
        }
        return !modal || el === modal || modal.contains(el);
    })
        .map((el) => ({
        order: order++,
        priority: priorityOf(el),
        candidate: { ref: refFor(el), role: roleOf(el), label: nameOf(el) },
    }))
        .sort((a, b) => a.priority - b.priority || a.order - b.order)
        .slice(0, MAX_CANDIDATES)
        .map((entry) => entry.candidate);
    const visibleText = (scope, viewportOnly) => {
        const lines = [];
        let length = 0;
        const walker = document.createTreeWalker(scope, NodeFilter.SHOW_TEXT);
        for (let node = walker.nextNode(); node; node = walker.nextNode()) {
            const parent = node.parentElement;
            if (!parent ||
                SKIP_TEXT_TAGS.has(parent.tagName.toLowerCase()) ||
                parent.getAttribute("aria-hidden") === "true") {
                continue;
            }
            const text = normalize(node.nodeValue);
            if (!text)
                continue;
            if (viewportOnly) {
                const rect = parent.getBoundingClientRect();
                if (rect.width < 1 || rect.height < 1 || !inViewport(rect)) {
                    continue;
                }
            }
            lines.push(text);
            length += text.length + 1;
            if (length > MAX_TEXT_CHARS)
                break;
        }
        return lines.join("\n");
    };
    snapshot.text =
        visibleText(modal || root, !modal) || visibleText(root, false);
    return snapshot;
}
