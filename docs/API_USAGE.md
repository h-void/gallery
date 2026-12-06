# Gallery HTTP API 调用规范与工作流指南（AI Agent 专用）

> **用途说明**：本文档专为**用户侧的多模态与编码 AI Agent** 编写。用户可将本文档直接作为上下文或 Skill 提供给自己的 Agent，使 Agent 能够通过 HTTP REST API 安全、自主地完成画师作品检索、压缩包解压、BLAKE3 去重、多模态看图角色识别与聚类打标、目录归档以及网盘任务派发。

---

## 1. Agent 核心操作铁律（Operational Guardrails）

Agent 在调用 Gallery API 时**必须**严格遵守以下规则：

1. **API 优先与主键不变量**：
   - 所有状态查询、解压、打标、删除与归档优先通过 HTTP API（默认 `http://<NAS_IP>:8899`，或读取环境变量 `GALLERY_API_URL`）完成。
   - `items.id` 是作品的**永久稳定主键**；文件重命名或目录移动仅改变 `items.file_path`，已绑定的角色标签与收藏状态始终跟随 `items.id`。
   - 获取作品预览图时，始终优先使用 `GET /api/file/preview?item_id={item_id}&max_edge=800`，避免手动拼接物理文件路径。
2. **并发文件锁与 `HTTP 409 Conflict` 区分处理**：
   - 扫描（`/api/scan*`）、哈希批次（`/api/hash/run`）、解压（`/api/archives/extract`）、打包（`/api/items/bundle`）、回收站操作（`/api/file/delete`、`/api/folders/delete`、`/api/recycle/*`）与目录归档执行（`/api/folder-renames/execute*`）共享服务端文件操作互斥锁。
   - 当上述接口返回文件锁冲突（`HTTP 409`，响应含 `"file operation"` 或 `"scan"`）时，轮询 `GET /api/scan/state`（间隔 `2s`，上限 60 次）直至 `status == "idle"` 后重试；对于业务语义冲突引起的 `409`（如同名角色已存在、还原目标路径已占用、CAS 版本不匹配、订阅轮次忙碌），直接按错误原因处理，不要盲目轮询重试。
   - 若服务刚启动返回 `HTTP 503 Service Unavailable`，轮询 `GET /api/health` 直至 `initializing == false`。
3. **破坏性与物理变更审批门（`[STOP & ASK]`）**：
   - 常规非破坏性整理（如解压压缩包、经视觉核验后的 `PUT /api/items/tags-by-name` 角色打标、以及由服务端防投毒门保护的 `POST /api/characters/clusters/commit` 聚类提交）可在用户任务授权下直接执行。
   - 在执行以下**批量删除、删除定义或大范围物理目录重命名**前（除非用户在当前指令中已明确要求直接执行），Agent 应先输出预览摘要表并等待用户确认：
     - `POST /api/file/delete-batch`、`DELETE /api/file/delete`、`POST /api/folders/delete`（批量去重或整目录移入回收站）及 `DELETE /api/recycle*`（彻底清空）
     - `DELETE /api/tags/{tag_id}`（删除标签定义）、`DELETE /api/characters/{character_id}`（删除角色定义）
     - `POST /api/folder-renames/execute` / `/execute-all`（执行物理目录重命名归档）
4. **安全删除原则（严禁绕过回收站）**：
   - 删除画廊内的重复或冗余文件时，必须调用 `POST /api/file/delete-batch`（单次上限 500 项，支持 `paths` 或 `item_ids`）或 `DELETE /api/file/delete?path={file_path}` 移入回收站（自动保留标签与收藏快照，可随时通过 `/api/recycle/{entry_id}/restore` 原路还原）。
   - Agent 下载到本地临时目录（如 `.tmp/`）的 JPEG 预览缩略图，在看图核验完毕后可直接清理。
5. **压缩包冷存储保护策略**：
   - 批量解压画师目录下的压缩包时，仅解压 `.zip`、`.rar` 以及**有密码保护（`encrypted: true`）的 `.7z`**。
   - **无密码的 `.7z` 压缩包**通常用于 PSD/CLIP 工程源文件或游戏的冷存储归档，除非用户明确指定解压某一个 `.7z`，否则批量整理时应跳过无密码 `.7z`。
6. **查询参数布尔值格式**：
   - 所有 URL 查询参数中的布尔值（`duplicates_only`、`untagged`、`inbox`、`undated`、`favorite_only`、`search_tags_only`）均支持 `true`/`false`、`1`/`0`、`yes`/`no`。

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
   - 服务端会自动尝试传入的 `password`、同目录 `.txt` 文本中的候选密码、网盘提取码以及该画师的历史成功密码。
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

### 工作流 B：基于 BLAKE3 内容哈希的精准去重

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

---

### 工作流 C：多模态角色聚类发现与批量裁决（推荐用于未整理画师）

针对存在大量未打标作品的画师，优先使用服务端完全连接聚类接口，每次只需看 1~2 张簇代表图即可完成整簇打标与参考图入库：

#### 步骤 0（可选）：查询全库待整理画师积压排行
- 调用 `GET /api/characters/clusters/backlog?limit=50`（可选 `&ignore_tags=tag1,tag2`）：纯 SQLite 聚合，零 ONNX 推理开销，按 `unorganized_count` 降序返回待整理画师列表（附 `cached_embeddings_count`），便于优先排程未整理画师。

#### 步骤 1：发现待整理聚类簇
```http
POST /api/characters/clusters/discover
Content-Type: application/json

{
  "artist_id": 104,
  "min_similarity": 0.7174,
  "max_clusters": 30,
  "after_item_id": 0
}
```
*(可选传入 `"ignore_tags": [...]` 额外指定不视作角色标签的属性/格式标签，服务端同时合并环境变量 `CHARACTER_CLUSTER_ATTRIBUTE_TAGS`。)*

**响应结构要点**：
- `total_artist_unorganized`、`truncated`、`next_after_item_id`：单次扫描上限 400 项；若 `truncated == true`，下一轮传入 `"after_item_id": next_after_item_id` 即可键集翻页越过未解的 `noise` / `UNKNOWN_CLUSTER`；
- `prefilter_candidates[]`：阶段 1 命中已建档角色的高置信候选列表（`item_id`、`character_name`、`score`），可在开启静默预筛或复核后直接落标；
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
  - `"UNKNOWN_CLUSTER"`：画面模糊、线索不足或无法确认身份（服务端将跳过写入，留待后续处理）。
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
  "after_item_id": 0,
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
> - 若步骤 1 使用了分页 `after_item_id` 或 `ignore_tags`，须在提交请求顶层带回；若使用了非默认 `min_similarity`，须带回在 `decisions[0].min_similarity`（或 `noise_decisions[0].min_similarity`）。
> - `characters[]` 中的 `series` 同时接受 `franchise` / `ip_work` 别名，且服务端按大小写无关复用已有角色行；若事务内检测到目标项已被并发整理，该决策会返回 `rejected/item_already_organized:<id>` 且零写入。

---

### 工作流 D：单作品 CCIP 识别、角色建档与按名批量打标

当处理零散作品或聚类未覆盖的单图时：

1. **对单件作品运行 CCIP 角色识别**：
   ```http
   POST /api/items/1024/character-recognition?top_k=5
   ```
   - 默认高置信度命中阈值为 `0.7174`，待复核区间为 `0.5739 ~ 0.7174`（`top_k` 通过 URL 查询参数传递，默认 `3`）。
2. **角色建档与上传标准立绘（当角色尚未入库时）**：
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
3. **按角色名称批量打标**：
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
   - `mode` 说明：
     - `"add"`：在同画师同哈希组上追加标签并集；
     - `"set"`：用 `tag_names` 覆盖同画师同哈希组的全部原有标签；
     - `"remove"`：从同画师同哈希组移除指定标签。
4. **清理冗余或错别字标签（`[STOP & ASK]`）**：
   - 先通过 `PUT /api/items/tags-by-name` 将旧标签作品迁移至标准角色名，再调用 `DELETE /api/tags/{tag_id}?artist_id={artist_id}` 删除冗余标签。

---

### 工作流 E：日期补全、文件夹原位标注与规则化目录归档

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

---

### 工作流 F：创作者订阅与 JDownloader 网盘任务派发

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

---

## 4. Python 零依赖客户端模板（内置 `503` 初始化与 `409` 写锁等待）

Agent 可直接复用以下 Python 标准库函数调用任意接口：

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

### 5.1 健康检查、日志与系统维护
| 方法 | 路径 | 请求参数 / 载荷要点 |
| --- | --- | --- |
| `GET` | `/api/health` | 返回 `status`, `ok`, `degraded`, `initializing`, `hash`, `backups` |
| `GET` | `/api/capabilities` | 返回 `read_only`, `writes`, `media`, `ml`, `db_mode` |
| `GET` | `/api/logs/tail` | 查询参数：`source=ui\|gallery\|startup`, `lines=60`（上限 2000 行 / 256 KiB） |
| `POST` | `/api/backup` | 立即触发一次 SQLite 在线备份 |
| `GET` | `/api/operation-log`, `/api/operation-log/history` | 查询近期操作日志、历史记录与错误摘要 |

### 5.2 画师、作品、标签与目录
| 方法 | 路径 | 请求参数 / 载荷要点 |
| --- | --- | --- |
| `GET` | `/api/items` | 查询参数：`artist_id`, `limit`（默认 100，≤500）, `offset`, `cursor`（仅限无 `artist_id`/`offset` 的全库检索）, `sort`, `media_type`, `image_only`, `archive_only`, `folder`, `tags`, `tag_id`, `untagged`, `undated`/`missing_date`, `inbox`, `duplicates_only`, `favorite_only`, `date_from`, `date_to`, `search`, `search_tags_only` |
| `GET` | `/api/items/{item_id}` | 返回单件作品完整元数据（`date`, `detected_date`, `manual_date`, `tags[]` 等） |
| `PUT` | `/api/items/{item_id}/favorite` | JSON：`{"favorite": true\|false}` |
| `PUT` | `/api/items/tags-by-name` | JSON：`{"item_ids": [int], "tag_names": [str], "mode": "add"\|"set"\|"remove"}` |
| `PUT` | `/api/items/tags` | JSON：`{"artist_id": int, "item_ids": [int], "tag_ids": [int], "mode": "add"\|"set"\|"remove"}` |
| `PUT` | `/api/items/date` | JSON：`{"artist_id": int, "item_ids": [int], "manual_date": "YYYY-MM-DD"\|"YYYY-MM"\|null}` |
| `POST` | `/api/items/bundle` | JSON：`{"artist_id": int, "item_ids": [int], "target_folder": str}` |
| `POST` / `GET` | `/api/items/dimensions/backfill`, `/status` | 触发或查询缺失媒体宽高尺寸的后台补全任务 |
| `GET` / `POST` | `/api/tags`, `/api/tags/search` | 查询参数：`artist_id`, `search`, `limit`；新建支持查询参数或 JSON `{"artist_id": int, "name": str}` |
| `PUT` / `DELETE` | `/api/tags/{tag_id}` | 删除传查询参数 `?artist_id={id}`；重命名传 `{"artist_id": int, "name": str}` |
| `POST` | `/api/tags/propagate-hash` | 将已有标签同步至同画师下相同 BLAKE3 哈希的副本 |
| `GET` | `/api/artists`, `/{artist_id}`, `/{artist_id}/stats`, `/{artist_id}/folder-paths`, `/api/artists/duplicates` | 画师列表、详情、统计覆盖率、目录路径列表与同名重复画师检测 |
| `GET` / `POST` | `/api/artists/{artist_id}/links`, `/links/reindex` | 获取或重新解析画师文本中的网盘链接与提取码 |
| `GET` / `POST` / `DELETE` | `/api/artists/{artist_id}/profile-links`, `/profile-links/{link_id}` | 管理画师社交主页与赞助订阅链接 |
| `GET` / `POST` / `DELETE` | `/api/artists/{artist_id}/archive-passwords` | 查询、保存（`{"password": str}`）或删除画师常用解压密码 |
| `GET` | `/api/folders` | 查询参数：`artist_id={id}`，返回层级目录树与归档状态 |
| `PUT` | `/api/folders/tags-by-name` | JSON：`{"artist_id": int, "folder": str, "tag_names": [str], "mode": "add"\|"set"\|"remove"}` |
| `PUT` | `/api/folders/tags` | 查询参数：`?artist_id={id}&folder={str}&tag_ids=1,2&mode=add\|set\|remove` |
| `POST` | `/api/folders/annotate` | JSON：`{"artist_id": int, "folder": str, "tag_names"?: [str], "tag_ids"?: [int], "mode"?: str, "manual_date"?: str, "keep_together"?: bool}` |
| `POST` / `DELETE` | `/api/folders/delete` | JSON：`{"artist_id": int, "folder": str}`，将整个文件夹内的媒体安全移入回收站 |

### 5.3 扫描、哈希、移动追踪与目录归档
| 方法 | 路径 | 请求参数 / 载荷要点 |
| --- | --- | --- |
| `POST` | `/api/scan`, `/api/scan/folder`, `/api/scan/stop` | 全库扫描 `/api/scan`；增量扫描 `/api/scan/folder?artist_id={id}&folder={str}` |
| `GET` | `/api/scan/state`, `/ws/scan` | 返回 `status`（`"idle"` 或 `"scanning"`）及进度详情 |
| `GET` / `POST` | `/api/hash/status` (`GET`), `/api/hash/run` (`POST`), `/api/content-hash` (`GET`) | 查询哈希队列深度、触发后台哈希批次或计算单文件 BLAKE3（`?path={str}`） |
| `GET` / `POST` | `/api/move-candidates`, `/auto-resolve`, `/{id}/confirm`, `/{id}/ignore`, `/{id}/new` | 查询或处理库外文件移动/重命名候选记录 |
| `GET` / `POST` | `/api/folder-renames` (`GET`), `/api/folder-renames/refresh` (`POST`) | 均通过查询参数 `?artist_id={id}` 指定画师（省略则作用于全库） |
| `GET` / `PUT` / `POST` | `/api/folder-renames/settings`, `/preview`, `/apply-template` | 读取/修改命名模板（默认 `{year}/{date} {tags}`）、预览或执行迁移 |
| `POST` | `/api/folder-renames/confirm-all`, `/unconfirm-all`, `/execute`, `/execute-all` | 单画师传 `{"artist_id": int}`（`/execute` 可附带 `"plan_ids"`）；全库 `/execute-all` 无请求体 |

### 5.4 媒体流、预览图、压缩包与回收站
| 方法 | 路径 | 请求参数 / 载荷要点 |
| --- | --- | --- |
| `GET` | `/api/file/preview` | 查询参数：`item_id={id}&max_edge=800` 或 `path={path}&max=800`（`item_id` 与 `path` 互斥，同传或均缺返回 `400`；支持提取 `.psd`/`.psb`/`.clip` 内嵌缩略图，缺失返回 `404`，预览槽位满载返回 `503`） |
| `GET` | `/api/file/text` | 查询参数：`path={file_path}`（上限 `512 KiB`，返回 `{"content": str}`） |
| `GET` | `/api/file`, `/api/file/stream` | 原始媒体文件流（支持 `ETag`、`304` 与 `206` 分段请求） |
| `POST` | `/api/archives/inspect` | JSON：`{"item_id": int, "file_path"?: str, "password"?: str}` |
| `POST` | `/api/archives/extract` | JSON：`{"item_id": int, "password"?: str, "target_mode": "current_folder"\|"new_folder", "recycle_source": bool}`（含 Shift-JIS/GBK 乱码文件名自动修复） |
| `GET` | `/api/archives/entry` | 预览或下载压缩包内单个条目 |
| `POST` | `/api/sources/compress-cold-storage` | JSON：`{"item_ids"?: [int], "artist_id"?: int}`（上限 `200` 项），将 `.psd`/`.psb`/`.clip` 打包校验为无密码 `.7z` 冷存储并将原文件移入回收站 |
| `POST` | `/api/file/delete-batch` | JSON：`{"paths"?: [str], "item_ids"?: [int]}`（上限 `500` 项），批量两阶段安全移入回收站 |
| `DELETE` | `/api/file/delete` | 查询参数：`?path={file_path}`，两阶段安全移入回收站 |
| `GET` / `POST` / `DELETE` | `/api/recycle`, `/api/recycle/{entry_id}/preview`, `/{entry_id}/restore`, `/{entry_id}`, `/restore-batch`, `/purge-batch`, `/clear` | 查看列表/缩略图、单条或批量（`{"entry_ids": [int]}`）还原、单条彻底删除（支持 `?record_only=1\|true` 清理系统回收站记录）、批量删除或清空回收站 |
| `GET` / `PUT` | `/api/recycle/settings` | 读取或切换回收站策略（飞牛系统回收站 vs 应用内部回收站） |

### 5.5 AI 角色识别与聚类整理
| 方法 | 路径 | 请求参数 / 载荷要点 |
| --- | --- | --- |
| `GET` / `POST` / `PUT` / `DELETE` | `/api/characters`, `/summary`, `/{character_id}` | 搜索：`?search={query}`（匹配角色名与作品 IP `series`）；新建/编辑：`{"name": str, "series"?: str\|null}` |
| `POST` | `/api/characters/{character_id}/references/upload` | Header：`Content-Type: application/octet-stream`，Body 为图片原始字节 |
| `GET` / `POST` / `DELETE` | `/api/characters/{character_id}/references`, `/{ref_id}`, `/{ref_id}/verify`, `/verify-all`, `/discover-candidates` | 查看、删除、挖掘候选参考图（`verified=0`）或审核转正（`verified=1`） |
| `POST` / `GET` | `/api/characters/import-from-tags/jobs`, `/jobs/current`, `/jobs/{job_id}/cancel` | 后台从已有单角色标签批量构建特征库 |
| `POST` | `/api/items/{item_id}/character-recognition` | 查询参数：`?top_k=5`（默认 `3`） |
| `GET` | `/api/characters/clusters/backlog` | 查询参数：`?limit=50&ignore_tags=`，纯 SQLite 返回待整理画师积压排行（含 `unorganized_count` 与 `cached_embeddings_count`） |
| `POST` | `/api/characters/clusters/discover` | JSON：`{"artist_id": int, "min_similarity"?: 0.7174, "max_clusters"?: int, "after_item_id"?: int, "ignore_tags"?: [str]}`（稳定 `cluster_id = 最小 item_id`，返回 `next_after_item_id`、`total_artist_unorganized`、`prefilter_candidates`、`clusters`、`noise_items`） |
| `POST` | `/api/characters/clusters/commit` | JSON：`{"artist_id": int, "decisions": [...], "noise_decisions"?: [...], "after_item_id"?: int, "ignore_tags"?: [str]}`（支持 `series`/`franchise`/`ip_work` 别名；分页参数放顶层，非默认 `min_similarity` 放在 `decisions[0].min_similarity` 或 `noise_decisions[0].min_similarity`） |
| `GET` / `PUT` / `POST` | `/api/ml-runtime/status`, `/api/ml-runtime/settings`, `/api/ml-runtime/retry` | 查询推理后端与模型下载进度、切换镜像源（`official`\|`china`）或重试 |

### 5.6 创作者订阅与 JDownloader 网盘桥接
| 方法 | 路径 | 请求参数 / 载荷要点 |
| --- | --- | --- |
| `GET` / `POST` / `DELETE` | `/api/pawchive/subscriptions`, `/{id}`, `/{id}/toggle`, `/{id}/mode`, `/{id}/summary`, `/{id}/posts` | 创作者订阅增删改查、启停切换、覆盖率摘要与帖子列表 |
| `GET` | `/api/pawchive/posts` | 查询参数：`subscription_id`, `state`, `day`, `artist_id`, `search`, `cursor`, `limit`（≤200） |
| `POST` | `/api/pawchive/check`, `/reconcile`, `/sync`, `/subscriptions/{id}/check`, `/subscriptions/{id}/reconcile` | 触发全库或单订阅发现检查、本地目录核对或完整同步下载轮次 |
| `POST` | `/api/pawchive/selections/preview`, `/selections`, `/attempts`, `/attempts/{attempt_id}/cancel` | 预览/冻结手动下载选集、启动幂等手动下载任务或取消任务 |
| `GET` / `POST` | `/api/pawchive/posts/{id}/files` (`GET`), `/files/{file_id}/retry` (`POST`), `/import` (`POST`) | 查看帖子逐文件状态、单文件重试或触发手动入库 |
| `GET` / `PUT` | `/api/netdisk/settings` | 读取或保存网盘桥接配置（`enabled`、`auto_start`、`auto_import`、`cleanup_after_import` 等） |
| `GET` | `/api/netdisk/connection` | 返回 `connected`, `handshaked`, `state`, `session_id`, `bridge_configured`, `move_isolated` |
| `GET` / `POST` | `/api/netdisk/jobs` | 列表返回 `state`（`issued`/`submitted`/`confirmed`）与 `state_label`；投递传 `{"post_ids": [int], "force": bool}` 或 `{"artist_id"?: int, "title"?: str, "date"?: str, "link": str, "password"?: str, "force": bool}` |
| `POST` | `/api/netdisk/jobs/{task_id}/{action}` | `action` 支持 `start`、`retry`、`import`、`pause`、`resume`、`remove`；必传 JSON 体 `{}` 或 `{"link_ids": [...]}` |
