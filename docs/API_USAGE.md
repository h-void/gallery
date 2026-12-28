# Gallery HTTP API 与 MCP 调用规范及工作流指南（AI Agent / 自动化 Bot 专用）

> **用途说明**：本文档专为**用户侧的多模态 AI Agent、编码 Agent 及外部自动化 Bot** 编写。用户可将本文档直接作为上下文或 Skill 提供给自己的 Agent / Bot，使其能够通过 HTTP REST API 或原生 Streamable HTTP MCP（`/mcp`）安全、自主地完成画师作品检索、压缩包试密解压、BLAKE3 与视觉近似去重、多模态看图角色识别与聚类打标、目录归档、网盘/aria2 任务派发，以及每日新下载内容的自动化推送与反向入库。

---

## 1. Agent 核心操作铁律（Operational Guardrails）

Agent 与自动化脚本在调用 Gallery API 时**必须**严格遵守以下规则：

1. **API 优先与主键不变量**：
   - 所有状态查询、解压、打标、删除、归档与外部入库优先通过 HTTP API（默认 `http://<NAS_IP>:8899`，或读取环境变量 `GALLERY_API_URL`）或原生 MCP 端点 `/mcp` 完成。
   - `items.id` 是作品的**永久稳定主键**；文件重命名、跨目录移动或目录归档仅改变 `items.file_path`，已绑定的角色标签、星级、虚拟图集与收藏状态始终跟随 `items.id`。
   - 获取作品预览图时，始终优先使用 `GET /api/file/preview?item_id={item_id}&max_edge=800`，避免手动拼接物理文件路径。
2. **能力边界、管理令牌、Origin 校验与 SFW 模式**：
   - 启动任务前可先调用 `GET /api/capabilities` 检查运行时能力开关（`read_only`、`writes`、`media`、`ml`、`db_mode`）：写接口在 `writes == false` 时返回 `501 Not Implemented`；媒体读取/预览/压缩包/阅读器/OPDS 在 `media == false` 时返回 `403 Forbidden`；AI 推理与 ML 状态/设置接口在 `ml == false` 时返回 `403 Forbidden`。
   - **管理令牌（`GALLERY_MANAGEMENT_TOKEN`）**：当服务端设置了 `GALLERY_MANAGEMENT_TOKEN` 环境变量时，以下受保护写接口必须在请求头携带 `x-gallery-management-token: <token>`（缺失或不匹配返回 `403`）：
     - `/api/pawchive/*`、`/api/v1/*`、`/api/netdisk/*`（不含回环免检桥接）、`/api/admin/*`、`/api/notifications/*`、`/api/workers/*`、`/api/mcp/*`、`/api/metadata/backfill`、`/api/phash/*`、`/api/stacks*`、`/api/wd14/*`、`/api/characters/embeddings/preembed`、`/api/ops/*`、`/api/ingest/settings`、`/api/ingest/token/rotate`、`/api/bridges/*`、`/api/reverse-lookup/*`。
   - **同站 `Origin` 校验**：所有非 `GET`/`HEAD`/`OPTIONS` 请求若携带 `Origin` 头则必须同站（跨站或 `Origin: null` 返回 `403`）；非浏览器 Agent/脚本不发 `Origin` 头可直接通过能力与令牌校验。仅回环签名的 `/api/pawchive/receipts`、`/api/v1/receipts`、`/api/netdisk/bridge/*` 以及独立令牌+CORS 的剪藏入库路由 `/api/ingest/check-url`、`/api/ingest/upload` 豁免同站限制。
   - **SFW 隐私过滤**：若服务端开启了 SFW 模式（`GET /api/sfw/settings`），受限作品会从列表/搜索/OPDS 中过滤，且直接访问单图、预览、元数据、阅读器或反查接口会返回 `403`。
3. **并发文件锁、`503` 初始化与 `HTTP 409 Conflict` 区分处理**：
   - 扫描（`/api/scan*`）、哈希批次（`/api/hash/run`）、解压（`/api/archives/extract`）、打包（`/api/items/bundle`）、回收站操作（`/api/file/delete*`、`/api/folders/delete`、`/api/recycle/*`）、画质去重（`/api/stacks/{id}/resolve-quality`）、目录归档/合并/跨画师移图（`/api/folder-renames/execute*`、`/api/organize/*`）共享服务端文件操作互斥锁。
   - 当上述接口返回文件锁冲突（`HTTP 409`，响应含 `"file operation"` 或 `"scan"`）时，轮询 `GET /api/scan/state`（间隔 `2s`，上限 60 次）直至 `status == "idle"` 后重试。
   - 对于业务语义冲突引起的 `409`——如同名角色已存在、还原目标路径已占用、CAS 版本不匹配、订阅轮次忙碌、或 **MCP 审批乐观并发漂移**（`conflict_type: "precondition_drift"`，响应附带 `drift` 差异摘要）——**切勿盲目轮询重试**，应按错误原因处理或重新拉取最新状态后重新提交提案。
   - 若服务刚启动返回 `HTTP 503 Service Unavailable`，轮询 `GET /api/health` 直至 `initializing == false`。
4. **破坏性与物理变更审批门（`[STOP & ASK]`）**：
   - 常规非破坏性整理（如解压压缩包、经视觉核验后的 `PUT /api/items/tags-by-name` 角色打标、以及由服务端防投毒门保护的 `POST /api/characters/clusters/commit` 聚类提交）可在用户任务授权下直接执行。
   - 若通过原生 MCP `/mcp` 接入，`propose_recycle_items` 与 `propose_archive_execute` 会被服务端**无条件强制**写入人工审批队列，需用户在维护页或 `/api/mcp/approvals/{id}/approve` 批准后才会落盘。
   - 通过直连 REST API 执行以下**批量删除、删除定义、大范围物理目录变更或数据库恢复**前（除非用户在当前指令中已明确要求直接执行），Agent 应先输出预览摘要表并等待用户确认：
     - `POST /api/file/delete-batch`、`DELETE /api/file/delete`、`POST /api/folders/delete`、`POST /api/stacks/{id}/resolve-quality`（批量去重/变体清理/整目录移入回收站）及 `DELETE /api/recycle*`（彻底清空）
     - `DELETE /api/tags/{tag_id}`（删除标签定义）、`DELETE /api/characters/{character_id}`（删除角色定义）
     - `POST /api/folder-renames/execute` / `/execute-all`（执行物理目录重命名归档）、`POST /api/organize/artists/merge/execute`（合并重复画师）、`POST /api/organize/items/cross-artist-move/execute`（跨画师移动文件）、`POST /api/artists/{artist_id}/folder-move/execute`（跨根目录迁移画师）
     - `POST /api/ops/db/restore-stage`（安排下次启动恢复数据库快照）
5. **安全删除原则（严禁绕过回收站）**：
   - 删除画廊内的重复或冗余文件时，必须调用 `POST /api/file/delete-batch`（单次上限 500 项，支持 `paths` 或 `item_ids`）或 `DELETE /api/file/delete?path={file_path}` 移入回收站（自动保留标签与收藏快照，可随时通过 `/api/recycle/{entry_id}/restore` 或 `/restore-batch` 原路还原）。
   - Agent 下载到本地临时目录（如 `.tmp/`）的预览缩略图，在看图核验完毕后可直接清理。
6. **压缩包冷存储保护策略**：
   - 批量解压画师目录下的压缩包时，仅解压 `.zip`、`.rar` 以及**有密码保护（`encrypted: true`）的 `.7z`**。
   - **无密码的 `.7z` 压缩包**通常用于 PSD/PSB/CLIP/KRA 工程源文件或游戏的冷存储归档，除非用户明确指定解压某一个 `.7z`，否则批量整理时应跳过无密码 `.7z`。
7. **查询参数布尔值格式**：
   - URL 查询参数中的布尔值（`duplicates_only`、`untagged`、`inbox`、`undated`、`favorite_only`、`search_tags_only`、`include_cooled`、`dry_run` 等）均支持 `true`/`false`、`1`/`0`、`yes`/`no`。

---

## 2. 视觉核验与角色打标准则（Multimodal Visual Ground Truth）

当 Agent 具备多模态看图能力并执行角色打标或聚类复核时，必须遵循以下准则：

1. **像素级视觉真值（禁止仅凭标题盲打标）**：
   - 文件夹名、帖子标题或文件名仅作为文本线索（`text_hints`），**绝不能不看图直接根据文件名盲目打标**。
   - 除已知角色高置信度预过滤命中（`top1 >= 0.7174` 且前两名分差 `gap >= 0.04`）外，以下情况均须下载预览图（`GET /api/file/preview?item_id={id}&max_edge=800`）进行多模态视觉核验：
     - 单图 CCIP 最高候选置信度 `< 0.7174`，或前两名候选分差 `< 0.04`；
     - 聚类簇的代表样本（`representative_samples`）身份裁决；
     - 文件名/目录名不含明确角色名，或作品为漫画、多图差分集、多人同框场景。
2. **单图物理出场判定标准（Per-Image Physical Presence）**：
   - 仅当某个角色的**物理身体**（含正侧面、可辨识背影、剪影，或经同系列上下文确认的标志性肢体/尾巴/耳朵）实际出现在该张画面中时，才为该图打上该角色标签。
   - 若单张画面中同时出现 $N$ 名可识别角色，则同时打上这 $N$ 名角色的标签。
   - 仅在台词气泡中提及名字、或画面中仅有脱离身体的孤立道具/玩偶而角色本人未出场时，**不打**该角色标签。
3. **角色标准参考图（Reference Art）入库标准**：
   - 调用 `POST /api/characters/{character_id}/references/upload` 上传角色参考图时，图片必须为**清晰的单人竖版立绘或全身/半身设定图**（建议分辨率 `width >= 350`、`height >= 500` 且 `width <= height * 1.05`），严禁将多人同框图、纯头像截屏或 Q 版表情包上传为标准参考图。

---

## 3. Agent 标准作业工作流（Step-by-Step Workflows）

### 工作流 A：画师盘点、密码提取与压缩包解压

1. **查找目标画师**：
   - 调用 `GET /api/artists` 获取画师列表，匹配目标画师的 `id`、`name` 与根目录 `path`。
   - 调用 `GET /api/artists/{artist_id}/stats` 与 `GET /api/folders?artist_id={artist_id}` 查看该画师的作品总数、目录树结构与归档状态。
2. **检索压缩包与同伴文本**：
   - 调用 `GET /api/items?artist_id={artist_id}&media_type=archive&limit=500` 列出该画师下所有压缩包。
   - 若需查找解压密码，可调用：
     - `GET /api/artists/{artist_id}/links`（查看服务端已从 `.txt`/`.html` 自动提取出的链接与提取码/密码）；
     - `GET /api/artists/{artist_id}/archive-passwords`（查看该画师常用解压密码库）；
     - 或检索文本项 `GET /api/items?artist_id={artist_id}&media_type=text&limit=200`，再调用 `GET /api/file/text?path={file_path}` 读取文本内容。
3. **预检压缩包（自动试密）**：
   ```http
   POST /api/archives/inspect
   Content-Type: application/json

   {
     "item_id": 2048,
     "password": "可选密码"
   }
   ```
   - 服务端会自动尝试传入的 `password`、同目录 `.txt` 文本中的候选密码、订阅正文/网盘提取码以及该画师的历史成功密码。
   - 检查返回的 `encrypted`、`needs_password` 与 `entries`。若为无密码 `.7z`（`file_path` 以 `.7z` 结尾且 `encrypted == false`），按冷存储策略默认跳过。
4. **原子解压并回收源压缩包**：
   ```http
   POST /api/archives/extract
   Content-Type: application/json

   {
     "item_id": 2048,
     "password": "已验证密码",
     "target_mode": "current_folder",
     "recycle_source": true
   }
   ```
   - `target_mode`：`"current_folder"`（解压至当前目录）或 `"new_folder"`（解压至同名新建子目录）。
   - `recycle_source: true`：解压成功后自动将源压缩包移入回收站。
5. **触发增量扫描与哈希计算**：
   - 解压完成后调用 `POST /api/scan/folder?artist_id={artist_id}`（可选附加 `&folder={subfolder}`），待 `GET /api/scan/state` 的 `status` 回到 `"idle"` 后调用 `POST /api/hash/run` 计算新文件 BLAKE3 哈希。

---

### 工作流 B：精准查重（BLAKE3）与视觉近似变体堆叠（pHash Stacks）

#### B1. 基于 BLAKE3 内容哈希的精准去重
1. **确保哈希计算完毕**：
   - 调用 `GET /api/hash/status`，确认 `items.remaining == 0` 且 `scan_candidates.remaining == 0`（若大于 `0`，调用 `POST /api/hash/run` 并等待完成）。
2. **分页拉取重复作品**：
   - 循环调用 `GET /api/items?artist_id={artist_id}&duplicates_only=true&limit=500&offset={offset}` 直至拉取完该画师全部重复项。
3. **按 `content_hash` 分组并挑选保留项（Canonical Selection）**：
   - 将返回的 `items` 按 `content_hash` 分组（仅处理组内数量 `>= 2` 的组）。
   - 在每个哈希组中挑选 **1 个保留项（Keep）**，其余作为 **待回收项（Delete）**，优先保留规则如下：
     1. 优先保留路径/目录名**不含** `(1)`、`(2)`、`(3)`、`副本`、`copy` 等重复后缀的文件；
     2. 优先保留已整理归档目录或 `display_date` / `file_mtime` 最早的原始文件；
     3. 默认跳过同一文件夹内部的重复文件（除非用户明确要求清理同目录内重复）。
4. **汇报审批并移入回收站（`[STOP & ASK]`）**：
   - 向用户展示去重预览表（保留路径 vs 待删路径、哈希值、释放空间）。
   - 获得用户批准后，调用批量回收站接口（或逐项 `DELETE /api/file/delete?path=...`）：
     ```http
     POST /api/file/delete-batch
     Content-Type: application/json

     {
       "item_ids": [1088, 1089]
     }
     ```

#### B2. 基于 dHash/pHash 的视觉近似查重与画质择优清理
当存在不同分辨率/压缩率的同一张图，或同构多版本差分图时：
1. **补齐视觉指纹**：先查 `GET /api/phash/status`，若有缺失则调用 `POST /api/phash/backfill`（可选 `{"artist_id": 104, "limit": 500}`）。
2. **以图找相似或自动分组堆叠**：
   - 单图查找近似：`GET /api/items/{item_id}/similar?max_distance=10&limit=30&same_artist=true`；
   - 自动聚成变体/画质重复堆叠：`POST /api/stacks/auto-group`（可选 `{"artist_id": 104, "max_quality_dist": 4, "max_variant_dist": 10, "replace_existing": false}`）；
   - 查看堆叠与服务端推荐保留项：`GET /api/stacks?artist_id=104&kind=quality_dup`。
3. **按画质择优保留并回收低画质副本（`[STOP & ASK]`）**：
   - 向用户确认每个堆叠的 `recommended_keep_id` 与待移入回收站的成员后，调用：
     ```http
     POST /api/stacks/{stack_id}/resolve-quality
     Content-Type: application/json

     {
       "keep_item_id": 1024
     }
     ```
     *(省略 `keep_item_id` 时使用服务端计算的 `recommended_keep_id`。)*

---

### 工作流 C：多模态角色聚类发现与批量裁决（推荐用于未整理画师）

针对存在大量未打标作品的画师，优先使用服务端完全连接聚类接口，每次只需看 1~2 张簇代表图即可完成整簇打标与参考图入库：

#### 步骤 0（可选）：查询待整理积压与预计算嵌入缓存
- 调用 `GET /api/characters/clusters/backlog?limit=50`（可选 `&ignore_tags=tag1,tag2&include_cooled=false`）：纯 SQLite 聚合，零 ONNX 推理开销，按 `unorganized_count` 降序返回待整理画师列表（附 `cached_embeddings_count`）。
- 如需批量预热独立缓存库 `ml_embeddings.db`，可先调用 `GET /api/characters/embeddings/status` 与 `POST /api/characters/embeddings/preembed`（`{"batch_size": 128}`）。

#### 步骤 1：发现待整理聚类簇
```http
POST /api/characters/clusters/discover
Content-Type: application/json

{
  "artist_id": 104,
  "min_similarity": 0.7174,
  "max_clusters": 30,
  "order_mode": "folder_aligned",
  "after_item_id": 0,
  "after_folder": null
}
```
*(可选传入 `"ignore_tags": [...]` 与 `"include_cooled": false`。推荐优先使用 `"order_mode": "folder_aligned"`，避免同一子文件夹的作品被分页边界切散；翻页时同时带回上一页返回的 `next_after_item_id` 与 `next_after_folder`。)*

**响应结构要点**：
- `total_artist_unorganized`、`truncated`、`next_after_item_id`、`next_after_folder`：单次扫描上限 400 项；若 `truncated == true`，下一轮传入对应的翻页游标即可越过未解的 `noise` / `UNKNOWN_CLUSTER`；
- `prefilter_candidates[]`：阶段 1 命中已建档角色的高置信候选列表（`item_id`、`character_name`、`score`）；
- `clusters[]`：每个簇包含：
  - `cluster_id`（稳定整数标识，取簇内最小 `item_id`，提交相邻簇不会导致其余簇 ID 漂移）
  - `item_ids`（该簇包含的所有作品 ID 列表）
  - `representative_samples[]`（1~2 张代表图：`item_id`、`role` 为 `"medoid"` 或 `"diverse"`、`preview_url` 如 `"/api/file/preview?item_id=1024&max_edge=768"`）
  - `text_hints[]`（服务端从该簇作品目录名、文件名及同目录 `.txt` 中按中英文括号分词并剥离日期、纯数字与通用平台/格式停用词后提取的文本词条）
  - `ccip_hint`（若主代表图在 `0.5739 ~ 0.7174` 待复核区间存在相似已知角色，则附带 `{"character_name", "score"}` 作为辅助交叉线索，否则为 `null`）
- `noise_items[]`（上限 32 项，另附 `noise_item_ids` 与 `noise_items_omitted`）：未成簇离散单图的 `item_id`、`preview_url`、`text_hints[]` 与 `ccip_hint`，可随 `noise_decisions` 一并裁决。

#### 步骤 2：下载代表图并按多模态规则核验
Agent 下载每个簇的 `representative_samples[].preview_url` 并结合 `text_hints` 出具结构化裁决：

- **裁决枚举（`verdict`）**：
  - `"CONFIRMED_CANON"`：确认为已知官方版权角色；
  - `"ORIGINAL_CHARACTER"`：画师原创自设（OC）/ 看板娘 / 无法对应任何官方作品的原创人物；
  - `"UNKNOWN_CLUSTER"`：画面模糊、线索不足或无法确认身份（服务端将跳过写入并记入冷却期，留待后续处理；可通过 `GET/DELETE /api/characters/clusters/cooldowns` 查看或重置冷却）。
- **防幻觉与服务端防投毒门（Server Anti-Poisoning Gates）**：
  - **严禁盲猜套用**：不认识的冷门角色必须归为 `"UNKNOWN_CLUSTER"`，绝不可根据发色/瞳色强行套用热门角色名。
  - **文本线索门（`matched_text_hint`）**：若判定为 `"CONFIRMED_CANON"`，必须检查 `text_hints` 数组中是否有对应原词。若有，将 `matched_text_hint` 设为该**完全一致的原词**（此时特征向量以 `verified=1` 正式入库）；若 `text_hints` 中无匹配词，或仅含纯数字、日期、通用平台/格式停用词，`matched_text_hint` 必须填 `null`（服务端仍会完成作品打标，但会将特征向量降级为 `verified=0` 候选状态并报告 `needs_review/hint_mismatch`，防止无文本印证的视觉误判污染检索底库）。
  - **多人画面门（`is_multi_character_shot`）**：若代表图中包含 `>= 2` 名独立角色，必须将 `is_multi_character_shot` 设为 `true`，并在 `characters` 数组中列出所有出场角色（服务端将只对作品打标，不将多人图写入单人参考向量库）。
  - **OC 门**：`verdict` 为 `"ORIGINAL_CHARACTER"` 时，服务端仅创建画师标签并打标，既不创建全局 `characters` 角色行，也不将向量写入通用版权角色底库。

#### 步骤 3：原子提交聚类裁决
完成代表图视觉核验后，调用 `POST /api/characters/clusters/commit` 一次性原子提交：
```http
POST /api/characters/clusters/commit
Content-Type: application/json

{
  "artist_id": 104,
  "order_mode": "folder_aligned",
  "after_item_id": 0,
  "after_folder": null,
  "decisions": [
    {
      "cluster_id": 1024,
      "item_ids": [1024, 1025, 1026, 1039],
      "verdict": "CONFIRMED_CANON",
      "matched_text_hint": "雷电将军",
      "is_multi_character_shot": false,
      "characters": [
        { "name": "雷电将军", "series": "原神" }
      ],
      "enroll_prototypes": []
    }
  ],
  "noise_decisions": []
}
```
> **说明**：
> - `enroll_prototypes` 传空数组 `[]` 时，服务端默认将簇内的 `medoid` 与 `diverse` 代表项注册为角色原型特征；请勿传入非代表项的 `item_id`（否则会因 `invalid_enroll_prototype` 被拒绝）。
> - 离散单图可通过可选的 `noise_decisions`（元素含 `item_id`、`verdict`、`matched_text_hint`、`is_multi_character_shot`、`characters`）同批原子提交。
> - 若步骤 1 使用了 `order_mode`、`after_item_id`、`after_folder`、`ignore_tags` 或 `include_cooled`，须在提交请求顶层原样带回；若使用了非默认 `min_similarity`，须带回在 `decisions[0].min_similarity`（或 `noise_decisions[0].min_similarity`）。
> - `characters[]` 中的 `series` 同时接受 `franchise` / `ip_work` 别名，且服务端按大小写无关复用已有角色行；若事务内检测到目标项已被并发整理，该决策会返回 `rejected/item_already_organized:<id>` 且零写入。
> - 定期维护参考底库时，可调用 `GET /api/characters/references/duplicates?min_similarity=0.90&limit=50` 审计跨角色或同角色近重复参考图，或查询 `GET /api/characters/recognition-results?status=needs_review` 并通过 `POST /api/characters/recognition-results/resolve` 批量处理待复核识别结果。

---

### 工作流 D：单作品 CCIP 识别、WD14 自动标签、溯源反查与按名批量打标

当处理零散作品或聚类未覆盖的单图时：

1. **对单件作品运行 CCIP 角色识别**：
   ```http
   POST /api/items/1024/character-recognition?top_k=5
   ```
   - 默认高置信度命中阈值为 `0.7174`，待复核区间为 `0.5739 ~ 0.7174`（`top_k` 通过 URL 查询参数传递，默认 `3`；可选 `&scoring_mode=raw|csls` 切换 CSLS 去中心化打分）。
2. **可选：WD14 自动打标与分级（独立表，不覆盖人工标签）**：
   - 检查状态 `GET /api/wd14/status`，批量触发 `POST /api/wd14/tag-batch`（`{"artist_id": 104, "limit": 16, "force": false}`），查看单图结果 `GET /api/items/{item_id}/auto-tags`。
3. **可选：溯源反查（SauceNAO / IQDB）与写入来源**：
   - 调用 `POST /api/items/{item_id}/reverse-lookup`（`{"provider": "saucenao"|"iqdb"|"links", "min_similarity": 65.0}`），服务端自动缩放为 ≤512px JPEG 上传查询；
   - 核验匹配结果后调用 `POST /api/items/{item_id}/apply-source`（`{"source_url": "...", "post_id": "...", "site": "pixiv", "author_handle": "...", "manual_date": "2026-05-15"}`）。
4. **角色建档与上传标准立绘（当角色尚未入库时）**：
   - 搜索角色是否已存在：`GET /api/characters?search=角色名`
   - 若不存在则新建角色：
     ```http
     POST /api/characters
     Content-Type: application/json

     { "name": "雷电将军", "series": "原神" }
     ```
   - 上传合格的单人竖版参考立绘（二进制原始图片字节）：
     ```http
     POST /api/characters/{character_id}/references/upload
     Content-Type: application/octet-stream

     <raw image binary bytes>
     ```
5. **按角色名称批量打标**：
   推荐使用 `PUT /api/items/tags-by-name`（无需预先查询 `tag_id`，不存在的标签会自动创建，且自动同步至同画师同 BLAKE3 哈希的所有副本）：
   ```http
   PUT /api/items/tags-by-name
   Content-Type: application/json

   {
     "item_ids": [1024, 1025],
     "tag_names": ["雷电将军", "八重神子"],
     "mode": "add"
   }
   ```
   - `mode` 说明：`"add"`（并集追加）、`"set"`（全量覆盖）、`"remove"`（移除指定标签）。
6. **清理冗余或错别字标签（`[STOP & ASK]`）**：
   - 先通过 `PUT /api/items/tags-by-name` 将旧标签作品迁移至标准角色名，再调用 `DELETE /api/tags/{tag_id}?artist_id={artist_id}` 删除冗余标签；也可通过 `/api/tags/aliases` 与 `/api/tags/implications` 维护别名和 IP 蕴含关系。

---

### 工作流 E：日期补全、目录归档、审计撤回与整理安全原语

1. **批量修改作品日期**：
   ```http
   PUT /api/items/date
   Content-Type: application/json

   {
     "artist_id": 104,
     "item_ids": [1024, 1025],
     "manual_date": "2026-05-15"
   }
   ```
   *(支持 `YYYY-MM-DD` 或 `YYYY-MM`，传 `null` 清空手动日期。)*
2. **对整个子文件夹就地标注角色与日期**：
   ```http
   POST /api/folders/annotate
   Content-Type: application/json

   {
     "artist_id": 104,
     "folder": "2026-05-15 untitled",
     "tag_names": ["雷电将军"],
     "mode": "add",
     "manual_date": "2026-05-15"
   }
   ```
3. **生成并执行目录重命名归档计划（默认模板 `{year}/{date} {tags}`）**：
   - **第一步（生成计划）**：`POST /api/folder-renames/refresh?artist_id=104`（注意 `artist_id` 必须通过 URL 查询参数传递；省略该参数会刷新全库所有画师）。
   - **第二步（预览计划）**：`GET /api/folder-renames?artist_id=104`，向用户展示源目录与目标目录对照表（`[STOP & ASK]`）。
   - **第三步（确认并执行）**：
     ```http
     POST /api/folder-renames/confirm-all
     Content-Type: application/json

     { "artist_id": 104 }
     ```
     ```http
     POST /api/folder-renames/execute
     Content-Type: application/json

     { "artist_id": 104 }
     ```
     *(执行前服务端会自动创建 SQLite 在线备份并重校验路径安全性。)*
   - **审计与撤回**：查看近期归档批次 `GET /api/organize/audit?limit=50`，若需回滚整批目录变更（含 `split_by_tag` 拆分），调用 `POST /api/organize/audit/{batch_id}/undo`。
4. **重复画师合并、跨画师移图与异步冷存储（`[STOP & ASK]`）**：
   - 合并重复画师：先 `POST /api/organize/artists/merge/preview`（`{"source_artist_id": 12, "target_artist_id": 104}`），确认后执行 `/execute`。
   - 跨画师移图：先 `POST /api/organize/items/cross-artist-move/preview`（`{"item_ids": [1024], "target_artist_id": 104, "target_subfolder": "2026/2026-05-15"}`），确认后执行 `/execute`。
   - 异步 `.7z` 工程源文件冷存储：批量较大时优先使用 `POST /api/sources/compress-cold-storage/async`（返回 `202 Accepted` 及 `job` 对象），并通过 `GET /api/sources/compress-cold-storage/jobs` 轮询进度。

---

### 工作流 F：创作者订阅、JDownloader 网盘桥接与多源/aria2 派发

1. **检查 JDownloader 桥接状态**：
   - 调用 `GET /api/netdisk/connection`，确认返回 `connected: true` 且 `handshaked: true`。
2. **检索待派发的网盘链接**：
   - **方式 1（来自创作者订阅帖子）**：
     - 调用 `GET /api/pawchive/subscriptions` 查找画师对应的 `subscription_id`；
     - 调用 `GET /api/pawchive/posts?subscription_id={id}&state=external&limit=200`（使用 `next_cursor` 翻页）获取所有包含外部网盘链接的帖子 `id`。
   - **方式 2（来自画师本地 `.txt` 文档或外部获取的独立分享链接）**：
     - 调用 `GET /api/artists/{artist_id}/links` 或 `GET /api/file/text?path=...` 提取网盘 URL 与提取码/解压密码。若 URL 已匹配 `kemono_posts.external_links` 可直接传 `link`；若为独立外链，同时传入 `artist_id`（及可选 `title`、`date`）即可直接绑定到该画师目录归档。
3. **派发下载任务至 JDownloader**：
   - **按订阅帖子 ID 批量派发**：
     ```http
     POST /api/netdisk/jobs
     Content-Type: application/json

     {
       "post_ids": [501, 502],
       "force": false
     }
     ```
   - **按分享链接与画师归属派发（支持已索引订阅帖链接或绑定 `artist_id` 的独立外链）**：
     ```http
     POST /api/netdisk/jobs
     Content-Type: application/json

     {
       "artist_id": 104,
       "title": "2025-02 Bonus Pack",
       "link": "https://mega.nz/file/xxxx#yyyy",
       "password": "optional_passcode",
       "force": false
     }
     ```
4. **查询任务状态与入库**：
   - 调用 `GET /api/netdisk/jobs` 查看任务协议状态 `state`（`issued`、`submitted`、`confirmed`）与展示状态 `state_label`（`待开始`、`下载中`、`待核对`、`需处理`、`待入库`、`已入库`）。
   - 对已下载完成且待入库的任务（`state == "confirmed"` 且 `state_label == "待入库"`），调用 `POST /api/netdisk/jobs/{task_id}/import`（请求体传 `{}` 或 `{"link_ids": [...]}`）自动解压并导入画师作品目录；任务控制动作支持 `start`、`retry`、`import`、`pause`、`resume`、`remove`。
5. **扩展订阅源（自定义 Kemono 镜像 / RSS 2.0 / Atom 1.0）与 `aria2` 派发**：
   - 添加订阅源：`POST /api/bridges/sources`（`{"kind": "rss"|"atom"|"kemono_mirror", "name": "...", "feed_url": "https://...", "artist_id": 104, "enabled": true}`），手动轮询 `POST /api/bridges/sources/{id}/poll`（可选 `{"dry_run": false, "dispatch_aria2": true}`）。
   - 直接派发至 `aria2`：`GET /api/bridges/aria2/status` 检查连通性，随后调用 `POST /api/bridges/aria2/dispatch`（`{"urls": ["https://..."], "filename": "pack.zip", "artist_id": 104}`）。

---

### 工作流 G：原生 MCP 服务端接入与人工审批流（推荐用于支持 MCP 的 AI Agent）

对于原生支持 **Model Context Protocol (Streamable HTTP)** 的 AI Agent / Bot（如各类 MCP 客户端、Claude/Codex/OpenClaw/Muse 等），可直接连接 Gallery 的 `/mcp` 端点，无需手写 REST 胶水代码：

1. **端点与协议**：
   - `POST /mcp`：JSON-RPC 2.0 请求入口（支持 `2025-03-26` 与 `2024-11-05`，单条或最多 64 条批量请求，单次请求体上限 2 MiB）；`initialize` 会签发 `Mcp-Session-Id` 响应头，后续请求原样带回。
   - `GET /mcp`：带 `Accept: text/event-stream` 建立 SSE 通道，实时接收审批队列变动通知（`notifications/resources/updated`，URI 为 `gallery://approvals/pending`）。
   - `DELETE /mcp`：终止当前 `Mcp-Session-Id` 会话（返回 `204 No Content`）。
   - 开关与策略：`GET / PUT /api/mcp/settings`（默认开启；`propose_recycle_items` 与 `propose_archive_execute` 强制需要人工审批，不可关闭）。
2. **暴露的 MCP Resources（只读）**：
   - `gallery://overview`：全库统计、BLAKE3 哈希队列、待整理角色积压与待审批计数；
   - `gallery://artists`：全部已索引画师及目录路径；
   - `gallery://approvals/pending`：当前等待人工审批的写操作提案列表。
3. **暴露的 MCP Tools（13 个）**：
   - **8 个只读工具（立即执行）**：`gallery_overview`、`list_artists`、`search_items`、`get_item_detail`、`list_tags`、`cluster_backlog`、`archive_preview`、`pawchive_daily_summary`（直接返回 Pawchive 每日/滚动小时自动下载汇总、分画师明细、网盘外链与失败文件清单，以及开箱即用的 `markdown_digest`）。
   - **5 个提案写工具（默认进入人工审批队列，返回 `approval_id` 与影响预览）**：
     - `propose_tag_items`（`item_ids`, `tag_names`, `mode`）
     - `propose_set_item_date`（`item_ids`, `manual_date`, `artist_id?`）
     - `propose_cluster_commit`（`artist_id`, `decisions`, `noise_decisions?`, `after_item_id?`, `ignore_tags?`）
     - `propose_recycle_items`（`item_ids?`, `paths?`；**强制人工审批**）
     - `propose_archive_execute`（`artist_id?`, `plan_ids?`, `dry_run?`, `all_artists?`；**强制人工审批**）
4. **人工审批与乐观并发（OCC `precondition_drift`）**：
   - 查询审批队列：`GET /api/mcp/approvals?status=pending&limit=50&offset=0`；
   - 批准执行：`POST /api/mcp/approvals/{id}/approve`；拒绝：`POST /api/mcp/approvals/{id}/reject`（可选 `{"reason": "..."}`）。
   - 每个提案入队时会记录目标状态摘要 `precondition_digest`；若批准执行前底层作品/标签/目录计划已发生外部改动，服务端会拒绝执行并返回 `HTTP 409`（含 `conflict_type: "precondition_drift"` 与 `drift` 差异明细），Agent 应重新查询最新状态后提交新提案。

---

### 工作流 H：外部自动化 Bot 集成（每日新下载推送 & 外部内容入库）

适用于需要“**把 Gallery 每天新下载/新入库的作品自动发到外部 Bot（Telegram / Discord / 飞书 / 自动化 Agent Bot）**”或“**从外部 Bot 自动推送图片入库到 Gallery**”的场景：

#### 场景 1：Gallery → 外部 Bot（Pawchive 每日自动下载总结 & 实时推送）
1. **方式 A（推荐）：一键拉取 Pawchive 每日/滚动下载总结**：
   ```http
   GET /api/pawchive/daily-summary?date=2026-12-28&tz_offset_minutes=480
   ```
   或按滚动小时窗口拉取（适合每天固定时间点运行的定时 Bot，例如每天早 8 点拉取过去 24 小时）：
   ```http
   GET /api/pawchive/daily-summary?hours=24
   ```
   *(同步镜像在 `GET /api/v1/daily-summary`；支持 MCP 的 Bot/Agent 也可直接调用只读工具 `pawchive_daily_summary`。)*
   - **查询参数（均可选）**：
     - `date`（别名 `day`）：`YYYY-MM-DD`，按自然日统计（默认服务端当天；与 `hours` 互斥）；
     - `hours`：`1..=168`，按过去 N 小时滚动统计（以实际下载验证时间 `verified_at`/`updated_at` 与帖子发现时间 `created_at` 为准，不会受旧帖发布日期干扰，且排除原本本地已存在的 `present` 文件）；
     - `tz_offset_minutes`：`-720..=840`（如东八区 `480`，默认服务端本地时区）；
     - `subscription_id`、`artist_id`、`include_items`（默认 `true`）、`max_posts`（默认 `100`，上限 `500`）。
   - **返回结构要点**：
     - `totals`：活跃订阅数、涉及画师数、新发现帖数、产生下载的帖数、纯网盘外链待处理帖数、下载文件数/总字节数、按类型分布（`image`/`video`/`archive`）、失败文件数与同步轮次统计；
     - `by_artist[]`：按画师汇总下载数、字节数、新发现/网盘外链/失败数及最多 4 张 `sample_preview_urls`；
     - `posts[]`、`failures[]`、`sync_runs[]`：每篇活动帖子的标题、下载数、外链、代表 `sample_items`（含 `item_id` 与受 SFW 门控的 `preview_url`）以及失败文件报错详情；
     - `markdown_digest`：可直接转发给聊天群/频道或交给大模型二次润色的中文 Markdown 每日总结文本。
2. **方式 B：实时事件触发（Webhook / Telegram / Bark / SSE）**：
   - **配置通知中心**：调用 `PUT /api/notifications/settings`（需管理令牌），启用 `webhook`（可设 `secret`，服务端发送 JSON 载荷并附带 `x-gallery-signature-256: sha256=<hmac>` 验签头）、`bark` 或 `telegram`（`bot_token` + `chat_id`），订阅 `events.subscription_new: true` 与 `events.scan_done: true`，并用 `POST /api/notifications/test` 验证连通性。
     - **SSRF 安全提示**：Webhook/Bark 默认拦截内网/本机 IP 与 `.local`/`.internal` 域名；若目标 Bot 部署在局域网或本机，须为 Gallery 设置环境变量 `GALLERY_ALLOW_PRIVATE_WEBHOOKS=1`。
     - **Telegram 通道说明**：Gallery 内置的 Telegram 通知通道调用 `sendMessage` 发送纯文本摘要（例如 `"订阅更新完成\n发现 N 条新帖，下载 M 个文件"`）；如需发送**图片、预览图或图包**，应由外部 Bot 收到 `webhook` 事件或定时调用 `GET /api/pawchive/daily-summary` 后，再拉取预览图/原图发送。
3. **方式 C：全库按入库时间游标拉取（覆盖非 Pawchive 的手动/剪藏入库）**：
   - 调 `GET /api/items?sort=scanned_desc&limit=100&offset=0`，利用返回项自带的 `scanned_at`（Unix 秒级入库时间戳）与 `id` 维护水位线；
   - 拉取媒体发送给 Bot：轻量化预览图 `GET /api/file/preview?item_id={item_id}&max_edge=1280`，原始文件流 `GET /api/file?path={file_path}` 或只读 `GET /opds/download/{item_id}`。

#### 场景 2：外部 Bot / 剪藏客户端 → Gallery（自动投递入库）
若外部 Bot 每天从其他来源下载了作品，希望自动去重并写入 Gallery：
1. **签发独立剪藏令牌**：调用 `POST /api/ingest/token/rotate`（需管理令牌），保存一次性返回的明文 `token`（请求头传 `X-Gallery-Clipper-Token: <token>` 或 `Authorization: Bearer <token>`）；按需通过 `PUT /api/ingest/settings` 配置默认目标根目录与允许的浏览器扩展 `allowed_origins`。
2. **上传前判重**：
   ```http
   POST /api/ingest/check-url
   X-Gallery-Clipper-Token: <token>
   Content-Type: application/json

   {
     "url": "https://www.pixiv.net/artworks/12345678",
     "author_url": "https://www.pixiv.net/users/99999",
     "blake3": "可选64位十六进制内容哈希"
   }
   ```
3. **原子上传入库（自动 `.part` 落盘 + BLAKE3 去重）**：
   - 支持**原始二进制流**（单次上限 `64 MiB`，通过请求头传递 `X-Gallery-Filename`、`X-Gallery-Artist-Id` / `X-Gallery-Artist-Name`、`X-Gallery-Tags`、`X-Gallery-Date`、`X-Gallery-Source-Url`、`X-Gallery-Author-Url`、`X-Gallery-Post-Id`、`X-Gallery-Site`、`X-Gallery-Author-Handle`），或 **JSON `data_base64`** 上传：
     ```http
     POST /api/ingest/upload
     X-Gallery-Clipper-Token: <token>
     Content-Type: application/json

     {
       "filename": "12345678_p0.png",
       "artist_name": "ArtistA",
       "tags": ["雷电将军"],
       "date": "2026-05-15",
       "source_url": "https://www.pixiv.net/artworks/12345678",
       "data_base64": "<base64-encoded-bytes>"
     }
     ```
   - 新文件入库返回 `201 Created`（`created: true`），命中 BLAKE3 重复返回 `200 OK`（`created: false`）。

---

## 4. Python 零依赖客户端模板（内置 `503` 初始化与 `409` 写锁等待）

Agent 与 Bot 可直接复用以下 Python 标准库函数调用任意接口：

```python
import json
import os
import time
import urllib.error
import urllib.parse
import urllib.request

BASE_URL = os.environ.get("GALLERY_API_URL", "http://127.0.0.1:8899").rstrip("/")
MGMT_TOKEN = os.environ.get("GALLERY_MANAGEMENT_TOKEN", "").strip()


def gallery_api(method: str, path: str, data=None, params=None, timeout: int = 60, max_retries: int = 3):
    url = f"{BASE_URL}{path}"
    if params:
        qs = urllib.parse.urlencode({k: v for k, v in params.items() if v is not None})
        if qs:
            url = f"{url}?{qs}"

    body = json.dumps(data).encode("utf-8") if data is not None else None

    for attempt in range(1, max_retries + 1):
        req = urllib.request.Request(url, data=body, method=method)
        req.add_header("Accept", "application/json")
        if MGMT_TOKEN:
            req.add_header("x-gallery-management-token", MGMT_TOKEN)
        if body is not None:
            req.add_header("Content-Type", "application/json")
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                raw = resp.read().decode("utf-8")
                return json.loads(raw) if raw else None
        except urllib.error.HTTPError as err:
            err_body = err.read().decode("utf-8", "replace")
            err_lower = err_body.lower()
            # 启动初始化中（503）：等待 /api/health 报告 initializing=false
            if err.code == 503 and attempt < max_retries:
                for _ in range(60):
                    time.sleep(2.0)
                    health = gallery_api("GET", "/api/health", max_retries=1) or {}
                    if not health.get("initializing"):
                        break
                continue
            # 仅当 409 为文件/扫描互斥锁冲突时轮询 /api/scan/state 等待释放
            if err.code == 409 and attempt < max_retries and (
                "file operation" in err_lower or "scan" in err_lower
            ):
                for _ in range(60):
                    time.sleep(2.0)
                    state = gallery_api("GET", "/api/scan/state", max_retries=1) or {}
                    if state.get("status") in ("idle", None):
                        break
                continue
            raise RuntimeError(f"HTTP {err.code} {path}: {err_body}")
```

---

## 5. 核心 API 路由速查表

### 5.1 健康检查、日志、实时事件、通知与后台调度
| 方法 | 路径 | 请求参数 / 载荷要点 |
| --- | --- | --- |
| `GET` | `/api/health` | 返回 `status`, `ok`, `degraded`, `degraded_reasons`, `initializing`, `hash`, `backups`, `media_roots`, `folder_archive` |
| `GET` | `/api/capabilities` | 返回 `read_only`, `writes`, `media`, `ml`, `db_mode` |
| `GET` | `/api/logs/tail` | 查询参数：`source=ui\|gallery\|startup`, `lines=60`（上限 2000 行 / 256 KiB） |
| `POST` | `/api/backup` | 立即触发一次 SQLite 在线备份 |
| `GET` | `/api/operation-log`, `/api/operation-log/history` | 查询近期操作日志、历史记录与错误摘要 |
| `GET` | `/metrics`, `/api/tasks/summary`, `/api/events/stream`, `/api/gateway/info` | Prometheus 指标、后台任务快照、SSE 实时事件流、反代路径/传输与网关诊断信息 |
| `GET` / `PUT` / `POST` | `/api/notifications/settings`, `/api/notifications/test` | 配置或测试 Webhook（支持 `secret` HMAC-SHA256 签名）、Bark 与 Telegram Bot 通知及事件开关（`scan_done`/`backup_failed`/`subscription_new`/`manual_review`/`health_degraded`）与冷却秒数 |
| `GET` / `PUT` | `/api/workers/schedule` | 读取或设置后台任务静默时段、暂停开关与 `HASH_MAX_MBPS` I/O 限速 |

### 5.2 画师、作品、标签与目录
| 方法 | 路径 | 请求参数 / 载荷要点 |
| --- | --- | --- |
| `GET` | `/api/items` | 查询参数：`artist_id`, `limit`（默认 100，≤500）, `offset`, `cursor`（仅限无 `artist_id`/`offset` 且无扩展筛选/随机/图集排序的全库检索）, `sort`（`date_desc`\|`date_asc`\|`scanned_desc`\|`name`\|`name_desc`\|`size`\|`size_asc`\|`random`\|`pool_order`）, `seed`, `media_type`, `image_only`, `archive_only`, `folder`, `tags`, `exclude_tags`, `tags_mode`（`and`\|`or`）, `tag_id`, `untagged`, `undated`/`missing_date`, `inbox`, `duplicates_only`, `favorite_only`, `date_from`, `date_to`, `min_width`/`max_width`/`min_height`/`max_height`, `aspect`, `min_stars`, `pool_id`, `search`, `search_tags_only` |
| `GET` | `/api/items/{item_id}` | 返回单件作品完整元数据（`date`, `detected_date`, `manual_date`, `scanned_at`, `tags[]` 等） |
| `PUT` | `/api/items/{item_id}/favorite` | JSON：`{"favorite": true\|false}` |
| `PUT` | `/api/items/tags-by-name` | JSON：`{"item_ids": [int], "tag_names": [str], "mode": "add"\|"set"\|"remove"}` |
| `PUT` | `/api/items/tags` | JSON：`{"artist_id": int, "item_ids": [int], "tag_ids": [int], "mode": "add"\|"set"\|"remove"}` |
| `PUT` | `/api/items/date` | JSON：`{"artist_id": int, "item_ids": [int], "manual_date": "YYYY-MM-DD"\|"YYYY-MM"\|null}` |
| `POST` | `/api/items/bundle` | JSON：`{"artist_id": int, "item_ids": [int], "target_folder": str}` |
| `POST` / `GET` | `/api/items/dimensions/backfill`, `/status` | 触发或查询缺失媒体宽高尺寸的后台补全任务 |
| `GET` / `POST` | `/api/tags`, `/api/tags/search` | 查询参数：`artist_id`, `search`, `limit`；新建支持查询参数或 JSON `{"artist_id": int, "name": str}` |
| `PUT` / `DELETE` | `/api/tags/{tag_id}` | 删除传查询参数 `?artist_id={id}`；重命名传 `{"artist_id": int, "name": str}` |
| `POST` | `/api/tags/propagate-hash` | 将已有标签同步至同画师下相同 BLAKE3 哈希的副本 |
| `GET` | `/api/artists`, `/{artist_id}`, `/{artist_id}/stats`, `/{artist_id}/references`, `/{artist_id}/folder-paths`, `/api/artists/duplicates` | 画师列表、详情、统计覆盖率、参考图、目录路径列表与同名重复画师检测 |
| `GET` / `POST` | `/api/artists/{artist_id}/links`, `/links/reindex` | 获取或重新解析画师文本中的网盘链接与提取码 |
| `GET` / `POST` / `DELETE` | `/api/artists/{artist_id}/profile-links`, `/profile-links/{link_id}` | 管理画师社交主页与赞助订阅链接 |
| `GET` / `POST` / `DELETE` | `/api/artists/{artist_id}/archive-passwords` | 查询、保存（`{"password": str}`）或删除画师常用解压密码 |
| `GET` / `PUT` | `/api/artists/covers`, `/api/artists/{artist_id}/cover` | 画师封面墙列表（支持 `q` 与 `sort=items\|size\|latest\|untagged`）与手动固定封面（`{"item_id": int\|null}`） |
| `GET` | `/api/folders`, `/api/media-roots`, `/api/media-roots/directories` | 画师层级目录树与归档状态；授权媒体根目录及其直接子目录 |
| `PUT` | `/api/folders/tags-by-name`, `/api/folders/tags` | 按名称（JSON）或 ID（查询参数）对整个目录批量打标 |
| `POST` | `/api/folders/annotate` | JSON：`{"artist_id": int, "folder": str, "tag_names"?: [str], "tag_ids"?: [int], "mode"?: str, "manual_date"?: str, "keep_together"?: bool}` |
| `POST` / `DELETE` | `/api/folders/delete` | JSON：`{"artist_id": int, "folder": str}`，将整个文件夹内的媒体安全移入回收站 |
| `POST` | `/api/artists/{artist_id}/folder-move/preview`, `/execute` | 预览或执行跨媒体根目录迁移整个画师目录（执行前自动在线备份） |

### 5.3 扫描、哈希、移动追踪与目录归档
| 方法 | 路径 | 请求参数 / 载荷要点 |
| --- | --- | --- |
| `POST` | `/api/scan`, `/api/scan/folder`, `/api/scan/stop` | 全库扫描 `/api/scan`；增量扫描 `/api/scan/folder?artist_id={id}&folder={str}`；停止扫描 `/api/scan/stop` |
| `GET` | `/api/scan/state`, `/ws/scan` | 返回 `status`（`"idle"` 或 `"scanning"`）及进度详情，或通过 WebSocket 实时订阅 |
| `GET` / `POST` | `/api/hash/status` (`GET`), `/api/hash/run` (`POST`), `/api/content-hash` (`GET`) | 查询哈希队列深度、触发后台哈希批次或计算单文件 BLAKE3（`?path={str}`） |
| `GET` / `POST` | `/api/scan-candidates`, `/resolve-existing`, `/apply-hash-unique`, `/apply-move`, `/create-new-item` | 列表查询（`status=pending\|candidate\|new\|resolved\|ignored`）或按哈希/移动/新建规则处理扫描候选项 |
| `GET` / `POST` | `/api/move-candidates`, `/groups`, `/move-history`, `/auto-resolve`, `/{id}/confirm`, `/{id}/ignore`, `/{id}/new`, `/groups/{old_id}/{new_id}/merge` | 查询或处理库外文件移动/重命名候选记录及跨画师移动分组 |
| `GET` / `PUT` / `POST` | `/api/folder-renames/auto`, `/auto/run` | 读取/开关自动归档（`{"enabled": bool}`）或按 `?artist_id={id}` 立即执行自动归档 |
| `GET` / `POST` | `/api/folder-renames` (`GET`), `/api/folder-renames/refresh` (`POST`), `/error-artists` (`GET`) | 均通过查询参数 `?artist_id={id}` 指定画师（省略则作用于全库）；`/error-artists` 分页返回失败计划统计 |
| `GET` / `PUT` / `POST` | `/api/folder-renames/settings`, `/preview`, `/apply-template` | 读取/修改命名模板（默认 `{year}/{date} {tags}`）、预览或执行迁移 |
| `POST` | `/api/folder-renames/confirm-all`, `/unconfirm-all`, `/execute`, `/execute-all`, `/plans/{plan_id}/{recheck,reconfirm,unconfirm,undo}` | 单画师传 `{"artist_id": int}`（`/execute` 可附带 `"plan_ids"`）；全库 `/execute-all` 无请求体；单计划复核/确认/回滚 |

### 5.4 媒体流、预览图、压缩包、冷存储与回收站
| 方法 | 路径 | 请求参数 / 载荷要点 |
| --- | --- | --- |
| `GET` | `/api/file/preview`, `/api/image-preview` | 查询参数：`item_id={id}&max_edge=800` 或 `path={path}&max=800`（`item_id` 与 `path` 互斥，同传或均缺返回 `400`；支持提取 `.psd`/`.psb`/`.clip`/`.kra` 内嵌缩略图及服务端启用的 WebP 协商；缺失返回 `404`，预览槽位满载返回 `503`） |
| `GET` | `/api/file/text` | 查询参数：`path={file_path}`（上限 `512 KiB`，返回 `{"content": str}`） |
| `GET` | `/api/file`, `/api/file/stream` | 原始媒体文件流（支持 `ETag`、`304` 与 `206` 分段请求） |
| `GET` / `POST` | `/api/file/video-frame`, `/video-compatible`, `/video-transcode`, `/video-transcode-status`, `/video-hls`, `/video-transcoded`, `/video-transcoded-segment/{key}/{segment}` | 视频抽帧（`?path=...&t=0.1`，`t` 须在 `0..=86400`）、播放兼容性检测及 BLAKE3 键控 HLS 转码播放 |
| `POST` | `/api/archives/inspect` | JSON：`{"item_id": int, "file_path"?: str, "password"?: str}` |
| `POST` | `/api/archives/extract` | JSON：`{"item_id": int, "password"?: str, "target_mode": "current_folder"\|"new_folder", "recycle_source": bool}`（含 Shift-JIS/GBK 乱码文件名自动修复） |
| `GET` / `POST` | `/api/archives/entry` | 预览或下载压缩包内单个条目（支持请求头/POST 传密） |
| `POST` / `GET` | `/api/sources/compress-cold-storage`, `/compress-cold-storage/async`, `/compress-cold-storage/jobs` | 同步（上限 200 项）或异步队列将 `.psd`/`.psb`/`.clip` 打包校验为无密码 `.7z` 冷存储并将原文件移入回收站 |
| `POST` | `/api/file/delete-batch` | JSON：`{"paths"?: [str], "item_ids"?: [int]}`（上限 `500` 项），批量两阶段安全移入回收站 |
| `DELETE` | `/api/file/delete` | 查询参数：`?path={file_path}`，两阶段安全移入回收站 |
| `GET` / `POST` / `DELETE` | `/api/recycle`, `/api/recycle/{entry_id}/preview`, `/{entry_id}/restore`, `/{entry_id}`, `/restore-batch`, `/purge-batch`, `/clear` | 查看列表/缩略图、单条或批量（`{"entry_ids": [int]}`）还原、单条彻底删除（支持 `?record_only=1\|true` 清理系统回收站记录）、批量删除或清空回收站 |
| `GET` / `PUT` | `/api/recycle/settings` | 读取或切换回收站策略（飞牛系统回收站 vs 应用内部回收站） |

### 5.5 AI 角色识别、聚类闭环与推理运行时
| 方法 | 路径 | 请求参数 / 载荷要点 |
| --- | --- | --- |
| `GET` / `POST` / `PUT` / `DELETE` | `/api/characters`, `/summary`, `/{character_id}` | 搜索：`?search={query}`（匹配角色名与作品 IP `series`）；新建/编辑：`{"name": str, "series"?: str\|null}` |
| `POST` / `GET` | `/api/characters/{character_id}/references/upload`, `/{character_id}/references/{reference_id}/image` | 上传参考图（Header `Content-Type: application/octet-stream`，Body 为图片原始字节）或获取参考缩略图 |
| `GET` / `POST` / `DELETE` | `/api/characters/{character_id}/references`, `/{ref_id}`, `/{ref_id}/verify`, `/verify-all`, `/discover-candidates`, `/api/characters/references/duplicates` | 查看、删除、挖掘候选参考图（`verified=0`）、审核转正（`verified=1`），或审计近重复参考图（`?min_similarity=0.90&limit=50`） |
| `POST` / `GET` | `/api/characters/import-from-tags/jobs`, `/jobs/current`, `/jobs/{job_id}/cancel` | 后台从已有单角色标签批量构建特征库 |
| `POST` | `/api/items/{item_id}/character-recognition` | 查询参数：`?top_k=5`（默认 `3`），可选 `&scoring_mode=raw\|csls` |
| `GET` | `/api/characters/clusters/backlog` | 查询参数：`?limit=50&ignore_tags=&include_cooled=false`，纯 SQLite 返回待整理画师积压排行（含 `unorganized_count` 与 `cached_embeddings_count`） |
| `POST` | `/api/characters/clusters/discover` | JSON：`{"artist_id": int, "min_similarity"?: 0.7174, "max_clusters"?: int, "order_mode"?: "id"\|"folder_aligned", "after_item_id"?: int, "after_folder"?: str\|null, "ignore_tags"?: [str], "include_cooled"?: bool}` |
| `POST` | `/api/characters/clusters/commit` | JSON：`{"artist_id": int, "decisions": [...], "noise_decisions"?: [...], "order_mode"?: str, "after_item_id"?: int, "after_folder"?: str\|null, "ignore_tags"?: [str], "include_cooled"?: bool}`（支持 `series`/`franchise`/`ip_work` 别名；分页参数放顶层，非默认 `min_similarity` 放在首条 decision） |
| `GET` / `POST` / `DELETE` | `/api/characters/embeddings/{status,preembed}`, `/api/characters/clusters/cooldowns`, `/api/characters/recognition-results`, `/recognition-results/resolve` | 独立嵌入缓存库状态与预热、未知/忽略簇冷却期查看与重置、待复核角色识别结果队列处理 |
| `GET` / `PUT` / `POST` | `/api/ml-runtime/status`, `/api/ml-runtime/settings`, `/api/ml-runtime/retry`, `/api/character-recognition/{status,model-signature}`, `/api/admin/rebuild-character-index` | 推理后端与模型下载进度、切换镜像源（`official`\|`china`）、重试、模型签名诊断与重建索引 |

### 5.6 创作者订阅（Pawchive）与 JDownloader 网盘桥接
| 方法 | 路径 | 请求参数 / 载荷要点 |
| --- | --- | --- |
| `GET` / `PUT` | `/api/pawchive/settings` | 读取或保存全局订阅设置并重算帖子状态（与 10 个 `/api/v1/*` 兼容路由镜像） |
| `GET` / `POST` / `DELETE` | `/api/pawchive/subscriptions`, `/{id}`, `/{id}/toggle`, `/{id}/mode`, `/{id}/summary`, `/{id}/posts` | 创作者订阅增删改查、启停切换、模式更新、覆盖率摘要与游标分页帖子列表 |
| `GET` | `/api/pawchive/daily-summary` | 只读每日/滚动下载总结（镜像 `/api/v1/daily-summary`）：`?date=YYYY-MM-DD`（或 `?hours=1..168`、`tz_offset_minutes`、`subscription_id`、`artist_id`、`include_items`、`max_posts`），返回 `totals`、`by_artist`、`posts`、`failures`、`sync_runs` 与 `markdown_digest` |
| `GET` | `/api/pawchive/posts`, `/api/pawchive/status`, `/api/pawchive/events`, `/api/pawchive/audit-evidence` | 跨订阅帖子列表（`subscription_id`, `state`, `day` 按发布日, `artist_id`, `search`, `cursor`, `limit` ≤200）、当前同步轮次状态、最新活动流与证据审计 |
| `POST` | `/api/pawchive/check`, `/reconcile`, `/sync`, `/subscriptions/{id}/check`, `/subscriptions/{id}/reconcile` | 触发全库或单订阅发现检查、本地目录核对或完整同步下载轮次（共享轮次槽位，忙时 `409`） |
| `POST` | `/api/pawchive/selections/preview`, `/selections`, `/attempts`, `/attempts/{attempt_id}/cancel` | 预览/冻结手动下载选集、启动幂等手动下载任务或取消任务 |
| `GET` / `POST` | `/api/pawchive/posts/{id}/{files,attempts,acquisition,candidates}`, `/files/{file_id}/retry`, `/import`, `/decisions`, `/accept-legacy-scope`, `/verify` | 查看逐文件/尝试/获取台账/候选、单文件重试、手动入库、记录可逆决策（`confirm`\|`ignore`\|`revoke`）或哈希校验 |
| `GET` / `POST` | `/api/pawchive/groups`, `/{group_id}`, `/pairing/preview`, `/naming/preview`, `/{group_id}/locations`, `/groups/index`, `/naming/apply` | 内容组检查、按日配对预览、命名模板预览与 CAS 保护迁移 |
| `GET` / `PUT` | `/api/netdisk/settings` | 读取或保存网盘桥接配置（`enabled`、`auto_start`、`auto_import`、`cleanup_after_import` 等） |
| `GET` / `POST` | `/api/netdisk/connection`, `/connect`, `/disconnect`, `/test`, `/path-check`, `/token/rotate`, `/script` | 检查连接状态（`connected`, `handshaked`, `state`, `session_id`, `bridge_configured`, `move_isolated`, `script_revision`）、连接/断开、测试、路径探测、轮换令牌或生成签名脚本 |
| `GET` / `POST` | `/api/netdisk/jobs` | 列表返回 `state`（`issued`/`submitted`/`confirmed`）与 `state_label`；投递传 `{"post_ids": [int], "force": bool}` 或 `{"artist_id"?: int, "title"?: str, "date"?: str, "link": str, "password"?: str, "force": bool}` |
| `POST` | `/api/netdisk/jobs/{task_id}/{action}` | `action` 支持 `start`、`retry`、`import`、`pause`、`resume`、`remove`；必传 JSON 体 `{}` 或 `{"link_ids": [...]}` |

### 5.7 元数据全文检索（FTS5）、视觉近似、堆叠、标签分类学、星级与虚拟图集
| 方法 | 路径 | 请求参数 / 载荷要点 |
| --- | --- | --- |
| `GET` / `POST` | `/api/items/{item_id}/metadata`, `/api/metadata/search`, `/api/metadata/status`, `/api/metadata/backfill` | 读取 PNG AI 提示词（A1111/ComfyUI/NovelAI）/EXIF/`gallery-dl` 侧车元数据（支持 `?refresh=1&include_workflow=1&apply_date=1`）、FTS5 全文检索（`?q=...&artist_id=&source_kind=&limit=`）、状态与批量补扫 |
| `GET` / `POST` / `PUT` / `DELETE` | `/api/phash/{status,backfill}`, `/api/items/{item_id}/similar`, `/api/stacks`, `/api/stacks/auto-group`, `/api/stacks/{id}`, `/api/stacks/{id}/resolve-quality` | 64 位 dHash/pHash 状态与回填、以图找相似（`?max_distance=10&limit=30&same_artist=false`）、变体/画质重复堆叠 CRUD、自动成组与画质择优清理 |
| `GET` / `POST` / `DELETE` | `/api/tags/aliases`, `/api/tags/aliases/{alias}`, `/api/tags/implications`, `/api/tags/expand` | 维护区分大小写的标签别名、无环 IP/作品蕴含关系与扩展展开查询（`?tag=...`） |
| `PUT` / `POST` | `/api/items/{item_id}/stars`, `/api/items/stars-batch` | 0–5 星评级：单图 `{"stars": 0..5}`，批量 `{"item_ids": [int], "stars": 0..5}` |
| `GET` / `POST` / `PUT` / `DELETE` | `/api/items/{item_id}/pools`, `/api/pools`, `/api/pools/{id}`, `/api/pools/{id}/items`, `/api/pools/{id}/reorder`, `/api/pools/{id}/items/{item_id}` | 跨画师有序虚拟图集（Pools）增删改查、批量加图、重排顺序（`{"item_ids": [...]}`）与移除成员 |

### 5.8 AI 安全（SFW）、WD14 自动打标、原生 MCP 与审批队列
| 方法 | 路径 | 请求参数 / 载荷要点 |
| --- | --- | --- |
| `GET` / `PUT` | `/api/sfw/settings`, `/api/items/{item_id}/rating`, `/api/items/{item_id}/auto-tags` | 服务端 SFW 开关配置、单图手动分级覆写（`{"rating": str, "manual_override": true}`）与自动标签查询 |
| `GET` / `PUT` / `POST` | `/api/wd14/status`, `/api/wd14/settings`, `/api/wd14/tag-batch` | 单槽位 WD14 自动打标状态、配置与批量打标（`{"artist_id"?: int, "item_ids"?: [int], "limit"?: 16, "force"?: false}`） |
| `POST` / `GET` / `DELETE` | `/mcp` | 原生 Streamable HTTP MCP（JSON-RPC 2.0 `POST`、SSE `GET`、终止会话 `DELETE`；暴露 3 个资源与 13 个工具，含 `pawchive_daily_summary`） |
| `GET` / `PUT` / `POST` | `/api/mcp/settings`, `/api/mcp/approvals`, `/api/mcp/approvals/{id}/{approve,reject}` | MCP 开关/审批策略、审批列表（`?status=pending\|approved\|rejected\|executed\|failed&limit=50&offset=0`）、批准执行（OCC 状态漂移返回 `409 precondition_drift`）与拒绝 |

### 5.9 整理安全原语、漫画/动图阅读器与只读 OPDS
| 方法 | 路径 | 请求参数 / 载荷要点 |
| --- | --- | --- |
| `GET` / `POST` | `/api/organize/audit`, `/api/organize/audit/{batch_id}/undo` | 查询归档审计批次并按批次原子撤回（支持 `split_by_tag`） |
| `POST` | `/api/organize/artists/merge/{preview,execute}`, `/api/organize/items/cross-artist-move/{preview,execute}` | 预览或执行重复画师合并（`{"source_artist_id", "target_artist_id"}`）与跨画师移图（`{"item_ids", "target_artist_id", "target_subfolder"?}`） |
| `GET` | `/api/reader/manifest`, `/api/reader/page/{item_id}/{page_index}`, `/api/reader/folder-page/{artist_id}/{page_index}` | 漫画/CBZ/目录阅读器清单与逐页图像流（受 `media` 与 SFW 门控） |
| `GET` | `/api/items/{item_id}/ugoira`, `/api/items/{item_id}/ugoira/frame/{index}` | Pixiv Ugoira ZIP 帧延时清单与单帧读取 |
| `GET` | `/opds`, `/opds/v2`, `/opds/v2/search`, `/opds/opensearch.xml`, `/opds/{artists,recent,archives,favorites,search}`, `/opds/artist/{artist_id}`, `/opds/download/{item_id}` | 严格只读 OPDS 1.2（Atom XML）与 OPDS 2.0（JSON）目录订阅流及按 `item_id` 原始下载 |

### 5.10 外部入库（Web Clipper）、多源/aria2 桥接、溯源反查与运维迁移
| 方法 | 路径 | 请求参数 / 载荷要点 |
| --- | --- | --- |
| `GET` / `PUT` / `POST` | `/api/ingest/settings`, `/api/ingest/token/rotate`, `/api/ingest/check-url`, `/api/ingest/upload` | 剪藏配置与一次性令牌轮换（管理令牌保护）；判重（`{"url", "author_url"?, "blake3"?}`）与二进制/JSON `data_base64` 原子入库（`X-Gallery-Clipper-Token` 认证，上限 64 MiB） |
| `GET` / `POST` / `PUT` / `DELETE` | `/api/bridges/sources`, `/api/bridges/sources/{id}`, `/api/bridges/sources/{id}/poll` | 自定义 Kemono 镜像 / RSS 2.0 / Atom 1.0 订阅源管理与轮询（支持 `dry_run`、`dispatch_aria2`） |
| `GET` / `PUT` / `POST` | `/api/bridges/aria2/{settings,status,dispatch}` | 原生 `aria2` JSON-RPC 2.0 配置、队列状态查询与任务派发（`{"url"\|"urls", "filename"?, "dir"?, "artist_id"?, "source_id"?}`） |
| `GET` / `PUT` / `POST` | `/api/reverse-lookup/settings`, `/api/items/{item_id}/reverse-lookup`, `/api/items/{item_id}/apply-source` | SauceNAO/IQDB 配置、单图反查（`{"provider": "saucenao"\|"iqdb"\|"links", "min_similarity"?}`）与应用溯源元数据/日期 |
| `POST` / `GET` | `/api/ops/db/quick-check`, `/api/ops/db/backups`, `/api/ops/db/backups/{filename}/download`, `/api/ops/db/restore-stage` | 只读数据库完整性检查、备份快照列表与流式下载、安排下次重启原子恢复（`{"filename": str}`） |
| `GET` / `PUT` / `POST` | `/api/stats/library-overview`, `/api/ops/remote-backup/{settings,status,run}`, `/api/ops/export/jsonl`, `/api/ops/import/{jsonl,external}` | 全库洞察分析（支持 `?refresh=1`）、AES-256-GCM 加密 WebDAV/S3 远端备份、便携 JSONL 导出/导入与只读 Eagle/Billfish/Hydrus 元数据导入 |
