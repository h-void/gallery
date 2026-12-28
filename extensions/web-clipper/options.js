/* Gallery Web Clipper — Options Page Controller */

'use strict';

(function initGalleryClipperOptions(globalScope) {
  const shared =
    typeof require === 'function'
      ? require('./shared.js')
      : globalScope.GalleryClipperShared;

  function validateOptionsForm(input) {
    const token = String(input?.clipperToken || '').trim();
    const defaultTags = String(input?.defaultTags || '').trim();
    const urlCheck = shared.validateBaseUrl(input?.galleryUrl);
    if (!urlCheck.ok) {
      const errors = {
        empty: '请填写 Gallery 服务地址',
        scheme: '服务地址仅支持 http:// 或 https://',
        invalid: 'Gallery 服务地址格式无效',
      };
      return { ok: false, error: errors[urlCheck.reason] || errors.invalid };
    }
    if (!token) {
      return { ok: false, error: '请填写 Clipper Token' };
    }
    return {
      ok: true,
      config: {
        galleryUrl: urlCheck.url,
        clipperToken: token,
        defaultTags,
      },
    };
  }

  function formatConnectionTestResult(res) {
    if (!res) {
      return { ok: false, text: '测试失败：未收到响应' };
    }
    if (res.ok) {
      return { ok: true, text: '连接成功：Gallery 已验证 Clipper Token 并就绪。' };
    }
    if (res.status === 401) {
      return { ok: false, text: '认证失败 (401)：Clipper Token 无效或已被轮换。' };
    }
    if (res.status === 403) {
      return { ok: false, text: '已被拒绝 (403)：请在 Gallery 中启用 Web Clipper。' };
    }
    return {
      ok: false,
      text: `连接失败：${res.error || '请检查地址与网络可达性'}`,
    };
  }

  async function initOptionsDom() {
    const byId = (id) => document.getElementById(id);
    const urlInput = byId('galleryUrl');
    const tokenInput = byId('clipperToken');
    const tagsInput = byId('defaultTags');
    const toggleBtn = byId('toggleTokenBtn');
    const statusMsg = byId('statusMsg');

    const setStatus = (ok, text) => {
      statusMsg.className = `status ${ok ? 'ok' : 'err'}`;
      statusMsg.textContent = text;
    };
    const readValidated = () => {
      const check = validateOptionsForm({
        galleryUrl: urlInput.value,
        clipperToken: tokenInput.value,
        defaultTags: tagsInput.value,
      });
      if (!check.ok) setStatus(false, check.error);
      return check.ok ? check.config : null;
    };

    const loaded = await chrome.runtime.sendMessage({ type: 'CLIPPER_GET_CONFIG' });
    if (loaded?.ok && loaded.config) {
      urlInput.value = loaded.config.galleryUrl || '';
      tokenInput.value = loaded.config.clipperToken || '';
      tagsInput.value = loaded.config.defaultTags || '';
    }

    toggleBtn?.addEventListener('click', () => {
      const hidden = tokenInput.type === 'password';
      tokenInput.type = hidden ? 'text' : 'password';
      toggleBtn.textContent = hidden ? '隐藏' : '显示';
    });

    byId('saveBtn')?.addEventListener('click', async () => {
      const config = readValidated();
      if (!config) return;
      await chrome.runtime.sendMessage({ type: 'CLIPPER_SAVE_CONFIG', config });
      urlInput.value = config.galleryUrl;
      setStatus(true, '设置已保存。');
    });

    byId('testBtn')?.addEventListener('click', async () => {
      const config = readValidated();
      if (!config) return;
      setStatus(true, '正在测试连接…');
      const res = await chrome.runtime.sendMessage({
        type: 'CLIPPER_TEST_CONNECTION',
        config,
      });
      const formatted = formatConnectionTestResult(res);
      setStatus(formatted.ok, formatted.text);
    });
  }

  if (typeof document !== 'undefined' && typeof chrome !== 'undefined' && chrome.runtime) {
    document.addEventListener('DOMContentLoaded', () => {
      initOptionsDom().catch(() => {});
    });
  }

  shared.exportApi(
    globalScope,
    'GalleryClipperOptions',
    { validateOptionsForm, formatConnectionTestResult },
    typeof module !== 'undefined' ? module : null,
  );
})(typeof globalThis !== 'undefined' ? globalThis : this);
