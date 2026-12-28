# Gallery Web Clipper (Manifest V3)

零外部依赖的浏览器剪藏扩展，支持将 Pixiv、X (Twitter)、Fanbox、Danbooru、ArtStation 等站点的高清插画一键入库至本地 Gallery，并提供实时判重徽标（`✓`）与基于画师主页链接的自动目录路由。

## 安全模型

- 本扩展**不要求**登录账号，也**不放宽** Gallery 主站 CSRF `management_gate`。
- 仅使用独立可轮换的 `clipper_token`（通过 `X-Gallery-Clipper-Token` 请求头发送）访问 `/api/ingest/check-url` 与 `/api/ingest/upload`。
- 服务端仅对这两个端点启用最小作用域 CORS（放行 `chrome-extension://`、`moz-extension://` 及配置白名单），其余所有主站路由不受影响。

## 一、在 Gallery 启用并生成 Clipper Token

1. 在 Gallery 维护界面（或通过本地 API `PUT /api/ingest/settings`）启用 Web Clipper：`{"enabled": true}`。
2. 点击「轮换生成 Token」（或调用 `POST /api/ingest/token/rotate`），**一次性**复制明文 `gclip_...` Token（服务端仅保存 SHA-256 哈希，后续 GET 不会再返回明文）。

## 二、本地加载扩展

### Chrome / Edge / Chromium

1. 打开 `chrome://extensions/`（Edge 为 `edge://extensions/`）。
2. 开启右上角「开发者模式（Developer mode）」。
3. 点击「加载已解压的扩展程序（Load unpacked）」，选择仓库内的 `extensions/web-clipper/` 目录。

### Firefox

1. 打开 `about:debugging#/runtime/this-firefox`。
2. 点击「临时载入附加组件（Load Temporary Add-on...）」，选择 `extensions/web-clipper/manifest.json`。

## 三、配置与使用

1. 点击扩展图标右上角「设置」（或在扩展管理页打开「扩展选项」）。
2. 填写：
   - **Gallery 服务地址**：例如 `http://192.168.1.5:8899` 或 `http://127.0.0.1:8899`
   - **Clipper Token**：步骤一复制的 `gclip_...`
3. 点击「测试连接」，确认返回「连接成功」后点击「保存设置」。
4. 浏览支持的画师作品页时：
   - 若页面已入库，扩展图标将自动显示绿色 `✓` 徽标；
   - 点击扩展图标可查看「已在库中」状态、自动匹配的画师路由，并支持批量选图、自定义画师名/标签/日期一键入库；
   - 在任意网页图片上右键选择「保存到 Gallery」即可快速单图入库。
