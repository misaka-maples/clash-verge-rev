globalThis.subscriptionSync = (() => {
  const staticFields = ['href', 'value', 'data-clipboard-text', 'text'];
  const fields = [...staticFields, 'click-copy'];

  function isUnsafeControl(value) {
    return typeof value === 'string' && /(?:重置|\breset\b)/i.test(value);
  }

  function isPublicHttpsHost(hostname) {
    const lower = (hostname || '').toLowerCase();
    return Boolean(lower) && lower.includes('.') && lower !== 'localhost' &&
      !lower.endsWith('.localhost') && !lower.endsWith('.local') &&
      !lower.endsWith('.invalid') && !lower.endsWith('.internal');
  }

  function isValidPanelUrl(value) {
    try {
      const url = new URL(value);
      return url.protocol === 'https:' && !url.username && !url.password && isPublicHttpsHost(url.hostname);
    } catch {
      return false;
    }
  }

  function normalizePairing(pairing) {
    if (typeof pairing?.endpoint !== 'string' || typeof pairing.token !== 'string' ||
        !/^[A-Za-z0-9_-]{32,256}$/.test(pairing.token)) return null;
    try {
      const url = new URL(pairing.endpoint);
      if (url.protocol !== 'http:' || url.hostname !== '127.0.0.1' || !url.port ||
          url.pathname !== '/commands/browser-sync' || url.username || url.password ||
          url.search || url.hash) return null;
      return { endpoint: url.href, token: pairing.token };
    } catch {
      return null;
    }
  }

  function normalizeSubscription(value) {
    if (typeof value !== 'string') return null;
    const text = value.trim();
    if (!text || text.length > 2048 || /[\s\u0000-\u001F\u007F]/u.test(text)) return null;
    if (/^(?:#|javascript:)/i.test(text)) return null;
    try {
      let url = new URL(text);
      if (['clash:', 'clash-verge:', 'clashmeta:'].includes(url.protocol)) {
        if (url.hostname !== 'install-config' || !['', '/'].includes(url.pathname) ||
            url.username || url.password || url.port || url.hash) return null;
        const links = url.searchParams.getAll('url');
        if (links.length !== 1 || links[0].length > 2048 || /[\s\u0000-\u001F\u007F]/u.test(links[0])) return null;
        url = new URL(links[0]);
      }
      if (url.protocol !== 'https:' || url.username || url.password || url.hash) return null;
      if (!isPublicHttpsHost(url.hostname)) return null;
      if (url.pathname === '/' && url.search === '') return null;
      return url.href;
    } catch {
      return null;
    }
  }

  function validateLocator(locator) {
    return typeof locator?.selector === 'string' && locator.selector.length > 0 &&
      locator.selector.length <= 512 && !/[\u0000-\u001F\u007F]/u.test(locator.selector) &&
      !/(:\/\/|\[\s*(?:href|value|data-clipboard-text|data-url|data-link)\s*[~|^$*]?=)/i.test(locator.selector) &&
      fields.includes(locator.field);
  }

  return Object.freeze({
    staticFields,
    fields,
    isValidPanelUrl,
    isUnsafeControl,
    normalizePairing,
    normalizeSubscription,
    validateLocator,
  });
})();
