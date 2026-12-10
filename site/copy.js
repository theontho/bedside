// A Copy button on each <pre class="copyable">, copying the command text.
(() => {
  const copy = async (text) => {
    if (navigator.clipboard && window.isSecureContext) {
      await navigator.clipboard.writeText(text);
      return;
    }
    // file:// and plain http: the clipboard API is not available
    const area = document.createElement("textarea");
    area.value = text;
    area.setAttribute("readonly", "");
    area.style.position = "fixed";
    area.style.opacity = "0";
    document.body.appendChild(area);
    area.select();
    document.execCommand("copy");
    area.remove();
  };

  for (const pre of document.querySelectorAll("pre.copyable")) {
    const code = pre.querySelector("code") || pre;
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "copy-btn";
    btn.textContent = "Copy";
    btn.setAttribute("aria-label", "Copy the commands");
    let timer;
    btn.addEventListener("click", async () => {
      try {
        await copy(code.textContent);
        btn.textContent = "Copied";
      } catch {
        btn.textContent = "Select and copy";
      }
      clearTimeout(timer);
      timer = setTimeout(() => (btn.textContent = "Copy"), 1500);
    });
    // the button sits on a wrapper, so it stays put while the block scrolls
    const wrap = document.createElement("div");
    wrap.className = "copy-wrap";
    pre.replaceWith(wrap);
    wrap.append(pre, btn);
  }
})();
