(() => {
  const { fields, staticFields, isValidPanelUrl, isUnsafeControl, normalizeSubscription, validateLocator } = globalThis.subscriptionSync;
  if (!isValidPanelUrl(location.href) || globalThis.subscriptionCollectorReady) return;
  globalThis.subscriptionCollectorReady = true;

  const transientClasses = new Set([
    'show', 'open', 'active', 'hover', 'focus', 'focused', 'selected',
    'visible', 'collapsed', 'collapsing', 'dropdown-menu-show',
    'is-open', 'is-active', 'is-focused', 'is-hovered',
  ]);

  function controlLabel(element) {
    return [
      element.textContent,
      element.getAttribute?.('title'),
      element.getAttribute?.('aria-label'),
      element.getAttribute?.('onclick'),
    ].filter(Boolean).join(' ');
  }

  function isDropdownToggle(element) {
    return Boolean(element?.matches?.('[data-toggle="dropdown"],[data-bs-toggle="dropdown"],[aria-haspopup="true"]'));
  }

  function readField(element, field) {
    const raw = field === 'text' ? element.textContent : field === 'value' ? element.value :
      field === 'href' && typeof element.href === 'string' ? element.href : element.getAttribute(field);
    return normalizeSubscription(raw);
  }

  function locate(locator) {
    if (!validateLocator(locator)) return { status: 'invalid_selector' };
    try {
      const matches = document.querySelectorAll(locator.selector);
      if (matches.length > 1) return { status: 'ambiguous_selector' };
      if (matches.length === 0) return { status: 'element_missing' };
      if (locator.field === 'click-copy') {
        return isUnsafeControl(controlLabel(matches[0]))
          ? { status: 'unsafe_control' }
          : { status: 'ready_for_click' };
      }
      const url = readField(matches[0], locator.field);
      return url ? { status: 'found', url } : { status: 'field_missing' };
    } catch {
      return { status: 'invalid_selector' };
    }
  }

  function readWhenReady(locator) {
    return new Promise((resolve) => {
      function finish(result) {
        observer.disconnect();
        clearTimeout(timeout);
        resolve(result);
      }
      function check() {
        const result = isValidPanelUrl(location.href) ? locate(locator) : { status: 'login_needed' };
        if (!['element_missing', 'field_missing'].includes(result.status)) finish(result);
      }
      const observer = new MutationObserver(check);
      const timeout = setTimeout(() => finish(isValidPanelUrl(location.href) ? locate(locator) : { status: 'login_needed' }), 8000);
      observer.observe(document.documentElement, { subtree: true, childList: true, attributes: true, characterData: true });
      check();
    });
  }

  function selectorFor(element) {
    const parts = [];
    for (let node = element; node && node !== document.documentElement; node = node.parentElement) {
      const tag = CSS.escape(node.localName);
      const isReadableName = (value) => /^[a-z][a-z0-9_-]{0,47}$/i.test(value) &&
        !/^[a-f0-9]{12,}$/i.test(value);
      const id = node.id;
      if (isReadableName(id)) {
        const selector = [`#${CSS.escape(id)}`, ...parts].join(' > ');
        const matches = document.querySelectorAll(selector);
        if (matches.length === 1 && matches[0] === element) return selector;
      }
      for (const name of node.classList) {
        if (!isReadableName(name) || transientClasses.has(name.toLowerCase())) continue;
        const selector = [`${tag}.${CSS.escape(name)}`, ...parts].join(' > ');
        const matches = document.querySelectorAll(selector);
        if (matches.length === 1 && matches[0] === element) return selector;
      }
      const siblings = Array.from(node.parentElement.children).filter((item) => item.localName === node.localName);
      parts.unshift(siblings.length === 1 ? tag : `${tag}:nth-of-type(${siblings.indexOf(node) + 1})`);
    }
    return parts.join(' > ');
  }

  function pointedField(target, selectedField) {
    const checkStatic = (selected) => {
      for (let node = target; node && node !== document.body; node = node.parentElement) {
        const candidates = (staticFields.includes(selected) ? [selected] : staticFields)
          .flatMap((field) => {
            const url = readField(node, field);
            return url ? [{ field, url }] : [];
          });
        if (candidates.length === 0) continue;
        if (new Set(candidates.map(({ url }) => url)).size !== 1) return { status: 'ambiguous_field' };
        const locator = { selector: selectorFor(node), field: candidates[0].field };
        return locate(locator).status === 'found' ? { status: 'picked', locator } : { status: 'invalid_selector' };
      }
      return null;
    };

    if (staticFields.includes(selectedField)) {
      return checkStatic(selectedField) || { status: 'field_missing' };
    }

    if (selectedField === 'auto') {
      const staticMatch = checkStatic('auto');
      if (staticMatch) return staticMatch;
    }

    if (selectedField === 'auto' || selectedField === 'click-copy') {
      const control = target.closest?.('a,button,[role="button"],[onclick],.dropdown-item,input') || target;
      if (!control || control === document.body || control === document.documentElement) {
        return { status: 'field_missing' };
      }
      if (isDropdownToggle(control)) {
        return { status: 'dropdown_toggle' };
      }
      if (isUnsafeControl(controlLabel(control))) {
        return { status: 'unsafe_control' };
      }
      const locator = { selector: selectorFor(control), field: 'click-copy' };
      return locate(locator).status === 'ready_for_click'
        ? { status: 'picked', locator }
        : { status: 'invalid_selector' };
    }

    return fields.includes(selectedField) ? { status: 'field_missing' } : { status: 'invalid_selector' };
  }

  let endPicker;

  function startPicker(nonce, field) {
    endPicker?.({ status: 'picker_cancelled' });
    let paused = false;

    const highlight = document.createElement('div');
    highlight.style.cssText = 'position:fixed;display:none;pointer-events:none;z-index:2147483646;border:2px solid #2563eb;background:rgba(37,99,235,0.14);border-radius:4px;box-sizing:border-box';

    const bar = document.createElement('div');
    bar.style.cssText = 'position:fixed;top:12px;left:50%;transform:translateX(-50%);z-index:2147483647;display:flex;align-items:center;gap:10px;max-width:calc(100vw - 24px);padding:10px 14px;border-radius:8px;background:#172133;color:#fff;font:13px/1.4 system-ui,sans-serif;box-shadow:0 8px 24px rgba(0,0,0,0.35)';

    const tip = document.createElement('span');
    const defaultTip = '点击「复制订阅链接」定位。按住 Alt 或点右侧暂停可先展开下拉菜单，按 Esc 取消。';
    tip.textContent = defaultTip;

    const toggleBtn = document.createElement('button');
    toggleBtn.type = 'button';
    toggleBtn.style.cssText = 'flex:none;padding:4px 10px;border:1px solid rgba(255,255,255,0.35);border-radius:6px;background:#2563eb;color:#fff;font:12px system-ui,sans-serif;cursor:pointer';
    const syncToggle = () => {
      toggleBtn.textContent = paused ? '继续拾取目标' : '暂停拾取(展开菜单)';
      toggleBtn.style.background = paused ? '#16a34a' : '#2563eb';
      if (paused) highlight.style.display = 'none';
    };
    syncToggle();

    const cancelBtn = document.createElement('button');
    cancelBtn.type = 'button';
    cancelBtn.textContent = '取消';
    cancelBtn.style.cssText = 'flex:none;padding:4px 10px;border:1px solid rgba(255,255,255,0.35);border-radius:6px;background:transparent;color:#fff;font:12px system-ui,sans-serif;cursor:pointer';

    bar.append(tip, toggleBtn, cancelBtn);

    function onMove(event) {
      if (paused || event.altKey || bar.contains(event.target)) {
        highlight.style.display = 'none';
        return;
      }
      const rect = event.target?.getBoundingClientRect?.();
      if (!rect || rect.width === 0 || rect.height === 0) {
        highlight.style.display = 'none';
        return;
      }
      highlight.style.display = 'block';
      highlight.style.left = `${rect.left}px`;
      highlight.style.top = `${rect.top}px`;
      highlight.style.width = `${rect.width}px`;
      highlight.style.height = `${rect.height}px`;
    }

    function onClick(event) {
      if (bar.contains(event.target)) return;
      if (paused || event.altKey) return;
      event.preventDefault();
      event.stopImmediatePropagation();
      const result = event.target ? pointedField(event.target, field) : { status: 'field_missing' };
      if (result.status === 'dropdown_toggle') {
        tip.textContent = '这是下拉菜单按钮：先点「暂停拾取(展开菜单)」或按住 Alt 点击展开，再点击「复制订阅链接」。';
        return;
      }
      if (result.status === 'unsafe_control') {
        tip.textContent = '已拦截：不能定位包含“重置”字样的按钮，请改选「复制订阅链接」。';
        return;
      }
      endPicker(result);
    }

    function cancel(event) {
      if (event.key === 'Escape') {
        event.preventDefault();
        endPicker({ status: 'picker_cancelled' });
      }
    }

    toggleBtn.addEventListener('click', (event) => {
      event.preventDefault();
      event.stopPropagation();
      paused = !paused;
      tip.textContent = paused
        ? '已暂停拾取：现在可以点击菜单展开，展开后点「继续拾取目标」。'
        : defaultTip;
      syncToggle();
    });

    cancelBtn.addEventListener('click', (event) => {
      event.preventDefault();
      event.stopPropagation();
      endPicker({ status: 'picker_cancelled' });
    });

    const timeout = setTimeout(() => endPicker?.({ status: 'picker_cancelled' }), 120000);
    endPicker = (result) => {
      clearTimeout(timeout);
      bar.remove();
      highlight.remove();
      window.removeEventListener('mousemove', onMove, true);
      window.removeEventListener('click', onClick, true);
      window.removeEventListener('keydown', cancel, true);
      endPicker = undefined;
      void browser.runtime.sendMessage({ action: 'picker-result', nonce, ...result }).catch(() => {});
    };

    document.documentElement.append(highlight, bar);
    window.addEventListener('mousemove', onMove, true);
    window.addEventListener('click', onClick, true);
    window.addEventListener('keydown', cancel, true);
  }

  browser.runtime.onMessage.addListener((message) => {
    if (!isValidPanelUrl(location.href)) return Promise.resolve({ status: 'login_needed' });
    if (message?.action === 'extract') return readWhenReady(message.locator);
    if (message?.action === 'mark-element') {
      startPicker(message.nonce, message.field);
      return Promise.resolve({ status: 'picker_ready' });
    }
    return undefined;
  });
})();
