const text = {
  pair_first: '先在 Clash 为现有订阅生成配对码。',
  bad_pairing: '配对码无效，请从 Clash 重新获取。',
  select_field: '已配对。请在已登录的 iKuuu 页面定位一次链接。',
  ready: '已设置定位。每 5 分钟在后台检查一次。',
  open_panel: '请先切到已登录的 https://ikuuu.top/user 页面。',
  picker_cancelled: '定位已取消。',
  unsafe_control: '已拦截：不会定位或点击包含“重置”字样的控件。',
  field_missing: '所选字段没有可读的订阅链接。请定位实际包含链接的元素。',
  ambiguous_field: '这个元素包含多个网址。请选择链接所在的字段，再定位一次。',
  element_missing: '在加载后的页面未找到这个元素，请重新定位。',
  ambiguous_selector: '选择器匹配多个元素，请用唯一选择器。',
  invalid_selector: '请选择唯一的 CSS 选择器和链接取值字段。',
  login_needed: '后台页面要求登录，请在普通 Firefox 标签页重新登录 iKuuu。',
  panel_timeout: '等待 iKuuu 页面加载超时。',
  page_unavailable: '暂时读不到 iKuuu 页面，稍后会重试。',
  checking: '正在打开后台页面并验证链接。',
  busy: '本机已有一次检查在运行。',
  pairing_denied: 'Clash 未接受配对码，请在 Clash 重新配对。',
  bridge_unavailable: '本机 Clash 同步接口无响应，请确认改版 Clash 正在运行。',
  setup_changed: '同步设置刚刚有变化，请重新测试。',
  unchanged: '订阅链接未变化。',
  verified: '首次核验成功，读到的链接和 Clash 原订阅一致。',
  updated: '原订阅已更新，Clash 已热刷新。',
  saved: '原订阅已保存，内核应用尚未确认。',
  needs_review: 'Clash 要求人工核对这条链接。',
  error: 'Clash 未接受这次更新。',
};

const pairingForm = document.getElementById('pairing-form');
const pairingInput = document.getElementById('pairing');
const controls = document.getElementById('controls');
const field = document.getElementById('field');
const locator = document.getElementById('locator');
const statusOutput = document.getElementById('status');
const checked = document.getElementById('checked');

function show(status, time) {
  statusOutput.textContent = text[status] || text.error;
  checked.hidden = typeof time !== 'number';
  if (!checked.hidden) {
    const date = new Date(time);
    checked.dateTime = date.toISOString();
    checked.textContent = date.toLocaleString('zh-CN');
  }
}

async function refresh() {
  const state = await browser.runtime.sendMessage({ action: 'read-state' });
  if (!state) return show('error');
  pairingForm.hidden = state.paired;
  controls.hidden = !state.paired;
  if (state.locator) {
    locator.value = state.locator.selector;
    field.value = state.locator.field;
  }
  document.getElementById('check').disabled = !state.locator;
  show(state.status?.value || (state.paired ? 'select_field' : 'pair_first'), state.status?.checkedAt);
}

async function command(message) {
  try {
    const result = await browser.runtime.sendMessage(message);
    show(result?.status);
    return result;
  } catch {
    show('error');
  }
}

pairingForm.addEventListener('submit', async (event) => {
  event.preventDefault();
  let pairing;
  try {
    pairing = JSON.parse(pairingInput.value);
  } catch {
    return show('bad_pairing');
  }
  const result = await command({ action: 'save-pairing', pairing });
  if (['select_field', 'ready'].includes(result?.status)) {
    pairingInput.value = '';
    await refresh();
  }
});

document.getElementById('pick').addEventListener('click', async () => {
  const result = await command({ action: 'mark-element', field: field.value });
  if (result?.status === 'picker_ready') window.close();
});

document.getElementById('locator-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  if (field.value === 'auto') return show('invalid_selector');
  show('checking');
  await command({ action: 'save-locator', locator: { field: field.value, selector: locator.value.trim() } });
  await refresh();
});

document.getElementById('check').addEventListener('click', () => {
  show('checking');
  void command({ action: 'check-now' });
});

document.getElementById('disconnect').addEventListener('click', async () => {
  await command({ action: 'disconnect' });
  locator.value = '';
  field.value = 'auto';
  await refresh();
});

browser.storage.onChanged.addListener((changes, area) => {
  if (area === 'local' && changes.status?.newValue) {
    const { value, checkedAt } = changes.status.newValue;
    show(value, checkedAt);
  }
});
void refresh().catch(() => show('error'));
