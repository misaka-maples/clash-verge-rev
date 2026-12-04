const sync = globalThis.subscriptionSync;
const alarmName = 'clash-subscription-sync';
const intervalMinutes = 5;
const acceptedStatuses = new Set(['unchanged', 'verified', 'updated', 'saved', 'needs_review', 'error']);
let checking = false;

async function setup() {
  return (await browser.storage.local.get('setup')).setup;
}

async function record(status, expectedRevision) {
  if (!expectedRevision || (await setup())?.revision === expectedRevision) {
    await browser.storage.local.set({ status: { value: status, checkedAt: Date.now() } });
  }
  return { status };
}

async function updateAlarm() {
  const activeSetup = await setup();
  const alarm = await browser.alarms.get(alarmName);
  if (activeSetup?.locator && !alarm) {
    await browser.alarms.create(alarmName, { periodInMinutes: intervalMinutes });
  } else if (!activeSetup?.locator && alarm) {
    await browser.alarms.clear(alarmName);
  }
}

async function injectCollector(tabId) {
  await browser.scripting.executeScript({ target: { tabId }, files: ['common.js', 'collector.js'] });
}

async function sendLink(activeSetup, candidate) {
  const url = sync.normalizeSubscription(candidate);
  if (!url) return record('field_missing', activeSetup.revision);
  if ((await setup())?.revision !== activeSetup.revision) return { status: 'setup_changed' };
  try {
    const response = await fetch(activeSetup.pairing.endpoint, {
      method: 'POST',
      headers: { Authorization: `Bearer ${activeSetup.pairing.token}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ url }),
      cache: 'no-store',
      credentials: 'omit',
      redirect: 'error',
      signal: AbortSignal.timeout(90000),
    });
    if (response.status === 401 || response.status === 403) return record('pairing_denied', activeSetup.revision);
    try {
      const { status } = await response.json();
      if (acceptedStatuses.has(status)) return record(status, activeSetup.revision);
    } catch {
      // The loopback port may have been reassigned after Clash Verge restarted.
    }
    return record('bridge_unavailable', activeSetup.revision);
  } catch {
    return record('bridge_unavailable', activeSetup.revision);
  }
}

async function waitForPanel(tabId, targetPanelUrl) {
  const expires = Date.now() + 25000;
  const loginRe = /(?:^|\/|#\/)(?:login|signin|sign-in|auth\/login|passport)(?:\/|\?|$)/i;
  let targetRoute = '';
  try {
    const parsed = new URL(targetPanelUrl);
    targetRoute = parsed.pathname + parsed.hash;
  } catch {}
  while (Date.now() < expires) {
    const tab = await browser.tabs.get(tabId);
    if (tab.status === 'complete' && tab.url && /^https?:/.test(tab.url)) {
      if (!sync.isValidPanelUrl(tab.url)) return 'login_needed';
      try {
        const cur = new URL(tab.url);
        const curRoute = cur.pathname + cur.hash;
        if (loginRe.test(curRoute) && !loginRe.test(targetRoute)) return 'login_needed';
      } catch {}
      return 'ready';
    }
    await new Promise((resolve) => setTimeout(resolve, 350));
  }
  return 'panel_timeout';
}

async function captureByClick(tabId, selector) {
  const results = await browser.scripting.executeScript({
    target: { tabId },
    world: 'MAIN',
    args: [selector],
    func: (targetSelector) => new Promise((resolve) => {
      const matches = document.querySelectorAll(targetSelector);
      if (matches.length > 1) return resolve({ status: 'ambiguous_selector' });
      if (matches.length === 0) return resolve({ status: 'element_missing' });
      const element = matches[0];
      const label = [
        element.textContent,
        element.getAttribute('title'),
        element.getAttribute('aria-label'),
        element.getAttribute('onclick'),
      ].filter(Boolean).join(' ');
      if (/(?:重置|\breset\b)/i.test(label)) {
        return resolve({ status: 'unsafe_control' });
      }

      let settled = false;
      const clipboardProto = typeof Clipboard !== 'undefined' ? Clipboard.prototype : null;
      const origProtoDesc = clipboardProto ? Object.getOwnPropertyDescriptor(clipboardProto, 'writeText') : null;
      const origClipboard = navigator.clipboard;
      const origOwnDesc = origClipboard ? Object.getOwnPropertyDescriptor(origClipboard, 'writeText') : null;
      const origExecCommand = typeof document.execCommand === 'function' ? document.execCommand : null;
      const origAnchorClick = HTMLAnchorElement.prototype.click;
      const origWindowOpen = window.open;
      let timer;

      function restore() {
        if (clipboardProto && origProtoDesc) {
          try { Object.defineProperty(clipboardProto, 'writeText', origProtoDesc); } catch {}
        }
        if (origClipboard) {
          try {
            if (origOwnDesc) Object.defineProperty(origClipboard, 'writeText', origOwnDesc);
            else delete origClipboard.writeText;
          } catch {}
        }
        if (origExecCommand) {
          try { document.execCommand = origExecCommand; } catch {}
        }
        try { HTMLAnchorElement.prototype.click = origAnchorClick; } catch {}
        try { window.open = origWindowOpen; } catch {}
      }

      function finish(result) {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        restore();
        resolve(result);
      }

      function consider(raw) {
        if (typeof raw !== 'string') return false;
        const trimmed = raw.trim();
        if (/^(?:https|clash|clash-verge|clashmeta):\/\//i.test(trimmed)) {
          finish({ status: 'found', url: trimmed });
          return true;
        }
        return false;
      }

      const fakeWriteText = (value) => {
        consider(value);
        return Promise.resolve();
      };
      if (clipboardProto && origProtoDesc?.configurable) {
        try {
          Object.defineProperty(clipboardProto, 'writeText', {
            configurable: true,
            writable: true,
            value: fakeWriteText,
          });
        } catch {}
      } else if (origClipboard) {
        try {
          Object.defineProperty(origClipboard, 'writeText', {
            configurable: true,
            writable: true,
            value: fakeWriteText,
          });
        } catch {}
      }

      if (origExecCommand) {
        try {
          document.execCommand = function (command, ...rest) {
            if (typeof command === 'string' && command.toLowerCase() === 'copy') {
              const active = document.activeElement;
              if (active && typeof active.value === 'string' && consider(active.value)) return true;
              const selected = window.getSelection?.()?.toString();
              if (selected && consider(selected)) return true;
              for (const input of document.querySelectorAll('textarea, input')) {
                if (typeof input.value === 'string' && consider(input.value)) return true;
              }
              const synthetic = new Event('copy', { bubbles: true, cancelable: true });
              Object.defineProperty(synthetic, 'clipboardData', {
                value: {
                  setData(_type, value) { consider(value); },
                  clearData() {},
                },
              });
              (active || document).dispatchEvent(synthetic);
              return true;
            }
            return origExecCommand.apply(this, [command, ...rest]);
          };
        } catch {}
      }

      try {
        HTMLAnchorElement.prototype.click = function (...args) {
          if (consider(this.href)) return undefined;
          return origAnchorClick.apply(this, args);
        };
      } catch {}

      try {
        window.open = function (url, ...args) {
          if (typeof url === 'string' && consider(url)) return null;
          return origWindowOpen.apply(this, [url, ...args]);
        };
      } catch {}

      timer = setTimeout(() => finish({ status: 'field_missing' }), 2500);
      try {
        element.click();
      } catch {
        finish({ status: 'field_missing' });
      }
    }),
  });
  return results?.[0]?.result || { status: 'field_missing' };
}

async function check() {
  if (checking) return { status: 'busy' };
  checking = true;
  let tabId;
  let activeSetup;
  try {
    activeSetup = await setup();
    if (!activeSetup?.locator || !sync.isValidPanelUrl(activeSetup.panelUrl)) {
      return { status: activeSetup ? 'select_field' : 'pair_first' };
    }
    await record('checking', activeSetup.revision);
    const tab = await browser.tabs.create({ url: activeSetup.panelUrl, active: false });
    tabId = tab.id;
    const page = await waitForPanel(tabId, activeSetup.panelUrl);
    if (page !== 'ready') return record(page, activeSetup.revision);
    await injectCollector(tabId);
    let result = await browser.tabs.sendMessage(tabId, { action: 'extract', locator: activeSetup.locator });
    if (result?.status === 'ready_for_click' && activeSetup.locator.field === 'click-copy') {
      result = await captureByClick(tabId, activeSetup.locator.selector);
    }
    if (result?.status !== 'found') return record(result?.status || 'page_unavailable', activeSetup.revision);
    return await sendLink(activeSetup, result.url);
  } catch {
    return record('page_unavailable', activeSetup?.revision);
  } finally {
    if (tabId !== undefined) {
      try {
        if (!(await browser.tabs.get(tabId)).active) await browser.tabs.remove(tabId);
      } catch {
        // The temporary tab may already be closed.
      }
    }
    checking = false;
  }
}

function isOwnPage(tab) {
  return tab?.id !== undefined && sync.isValidPanelUrl(tab.url);
}

async function beginPick(field) {
  const activeSetup = await setup();
  if (!activeSetup) return { status: 'pair_first' };
  if (field !== 'auto' && !sync.fields.includes(field)) return { status: 'invalid_selector' };
  const [tab] = await browser.tabs.query({ active: true, currentWindow: true });
  if (!isOwnPage(tab)) return { status: 'open_panel' };
  const nonce = crypto.randomUUID();
  const pick = { nonce, tabId: tab.id, revision: activeSetup.revision, deadline: Date.now() + 125000 };
  try {
    await injectCollector(tab.id);
    await browser.storage.session.set({ pick });
    const result = await browser.tabs.sendMessage(tab.id, { action: 'mark-element', nonce, field });
    return { status: result?.status || 'page_unavailable' };
  } catch {
    return { status: 'page_unavailable' };
  }
}

async function picked(message, sender) {
  const pick = (await browser.storage.session.get('pick')).pick;
  if (!pick || pick.nonce !== message.nonce || pick.tabId !== sender.tab?.id ||
      !sync.isValidPanelUrl(sender.url) || Date.now() > pick.deadline) return undefined;
  await browser.storage.session.remove('pick');
  const activeSetup = await setup();
  if (activeSetup?.revision !== pick.revision) return { status: 'setup_changed' };
  if (message.status !== 'picked' || !sync.validateLocator(message.locator)) {
    const errors = ['picker_cancelled', 'unsafe_control', 'field_missing', 'ambiguous_field', 'invalid_selector'];
    return record(errors.includes(message.status) ? message.status : 'invalid_selector', activeSetup.revision);
  }
  await browser.storage.local.set({
    setup: { ...activeSetup, panelUrl: sender.url, locator: message.locator, revision: crypto.randomUUID() },
  });
  await updateAlarm();
  return check();
}

browser.runtime.onMessage.addListener((message, sender) => {
  if (message?.action === 'picker-result') return picked(message, sender);
  if (sender.tab || !sender.url?.startsWith(browser.runtime.getURL('popup.html'))) return undefined;
  switch (message?.action) {
    case 'read-state':
      return browser.storage.local.get(['setup', 'status']).then(({ setup: config, status }) => ({
        paired: Boolean(config), locator: config?.locator, status,
      }));
    case 'save-pairing':
      return (async () => {
        const pairing = sync.normalizePairing(message.pairing);
        if (!pairing) return { status: 'bad_pairing' };
        const current = await setup();
        const locator = current?.locator;
        await browser.storage.local.set({ setup: { pairing, locator, revision: crypto.randomUUID() } });
        await updateAlarm();
        return record(locator ? 'ready' : 'select_field');
      })();
    case 'mark-element':
      return beginPick(message.field);
    case 'save-locator':
      return (async () => {
        const activeSetup = await setup();
        if (!activeSetup) return { status: 'pair_first' };
        if (!sync.validateLocator(message.locator)) return { status: 'invalid_selector' };
        let panelUrl = activeSetup.panelUrl;
        if (!sync.isValidPanelUrl(panelUrl)) {
          const [tab] = await browser.tabs.query({ active: true, currentWindow: true });
          if (sync.isValidPanelUrl(tab?.url)) panelUrl = tab.url;
        }
        if (!sync.isValidPanelUrl(panelUrl)) return { status: 'open_panel' };
        await browser.storage.local.set({
          setup: { ...activeSetup, panelUrl, locator: message.locator, revision: crypto.randomUUID() },
        });
        await updateAlarm();
        return check();
      })();
    case 'check-now':
      return check();
    case 'disconnect':
      return (async () => {
        await browser.storage.local.remove(['setup', 'status']);
        await browser.storage.session.remove('pick');
        await updateAlarm();
        return { status: 'pair_first' };
      })();
    default:
      return undefined;
  }
});

browser.alarms.onAlarm.addListener((event) => {
  if (event.name === alarmName) void check();
});
browser.runtime.onStartup.addListener(() => void updateAlarm());
browser.runtime.onInstalled.addListener(() => void updateAlarm());
