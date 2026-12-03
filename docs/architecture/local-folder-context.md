# Folder trên máy làm context cho meeting (đã duyệt, đã làm)

Trạng thái: **ĐÃ DUYỆT** 2026-12-03 với thay đổi: RAG chạy hoàn toàn trên máy, source code KHÔNG được gửi đi embed; chỉ các đoạn liên quan đến câu đang nói được đưa vào prompt OpenAI.

## 0. Context đang chảy thế nào (hiện trạng)

| Nơi dùng | Cách lấy context | File |
|---|---|---|
| Gợi ý trong pill (suggestion worker) | Mỗi turn: `decide` → `retrieve` → `generate`. `retrieve` gọi `KnowledgeRetriever::retrieve(KnowledgeQuery{workspace, room, query = text của turn, top_k=3})`, timeout 3000 ms, cắt 1200 ký tự/snippet, trả `GroundedSnippet{chunk_id,title,text,score,kind}` (có citation). | `crates/modules/assistant/src/suggestion/engine.rs:828`, `suggestion/ports.rs:153-191` |
| WarpBot ask (pill → `External.tsx:588` → `POST /meetings/{room}/ask`, scope `meeting+docs`) | Transcript + meeting info + `KnowledgeRetriever` với `doc_top_k` | `chat/service.rs:243,543` |
| Summary / follow-up sau meeting | Transcript + "meeting memory" (summary cũ, open items). **Không** dùng retrieval tài liệu. | `summary/service.rs:464-532` |
| Retriever thực tế | `ServiceRetriever` (crate `ai-plane`) → module `knowledge`: tài liệu upload của workspace, chunk + embed (OpenAI platform key) → `VectorStore` (Qdrant nếu có `QDRANT_URL`, không thì in-memory) + mirror `knowledge.chunks` trong Postgres. | `crates/shared/ai-plane/src/knowledge.rs:152` |
| App macOS | Không sandbox (`app-sandbox=false`), Rust core `copilot-core` link qua UniFFI (`CopilotCore.xcframework`), web gọi native qua `window.warptalkNative`. | `apps/macos/Resources/WarpTalk.entitlements`, `apps/macos/BRIDGE.md` |

Điểm mấu chốt: cả 3 chỗ dùng chung **một port** `KnowledgeRetriever`. Nếu thêm nguồn "folder trên máy" vào sau port này thì suggestion + WarpBot có context gần như miễn phí; summary cần thêm một block prompt.

## 1. Quyết định chính

### 1.1 Chọn folder ở đâu → **danh sách folder theo máy, gắn vào từng meeting**
- Đường dẫn chỉ có nghĩa trên một máy Mac, nên **danh sách "Project folders" lưu trên máy** (trong app macOS: `~/Library/Application Support/WarpTalk/context/folders.json`), không lưu ở server, không ở cấp workspace.
- **Mỗi meeting chọn 0 hoặc 1 folder** (chip "📁 tên-folder" trên pill và trên màn hình bắt đầu meeting). Mặc định là folder dùng lần trước; đổi được giữa meeting.
- Không làm cấp workspace vì: máy đồng nghiệp không có folder đó, và index cấp workspace sẽ lộ code cho mọi thành viên.
- Server chỉ biết **tên hiển thị** của folder gắn với room (`context_label`), không biết đường dẫn tuyệt đối.

### 1.2 Index ở đâu → **trên máy** (Rust trong `copilot-core`), server không lưu index
- Đi folder, lọc, che secret, chunk, lưu vector, tìm kiếm: **tất cả chạy trên Mac**, trong Rust (`crates/pipeline/copilot-core`, module mới `context_index`, xuất qua UniFFI). Test được bằng `cargo test`, không phải viết logic này bằng Swift.
- Embedding: **không gửi code cho provider nào để embed**. Tìm kiếm trên máy = BM25 hiểu identifier (tách camelCase/snake_case, boost đường dẫn) + vector on-device tuỳ chọn (Apple `NLContextualEmbedding`, chạy trong app, không tải model ngoài), trộn bằng RRF. Query gồm câu gốc + bản dịch mà meeting đã có (giúp câu tiếng Việt khớp code tiếng Anh).
- Index lưu trên Mac (`~/Library/Application Support/WarpTalk/context/<hash folder>/index.json`), chỉ đọc lại file có `mtime/size` đổi.
- Lý do không upload index lên server: server prod chưa có Qdrant (in-memory, mất khi restart), RAM 2 GB dùng chung, và việc lưu toàn bộ code của user ở server là rủi ro riêng tư lớn nhất của tính năng này. Với thiết kế này, thứ duy nhất nằm lại server là **vài snippet liên quan đến câu đang nói**.

### 1.3 Luồng lúc meeting (retrieval theo câu đang nói)
```
turn final (transcript) ──► External.tsx ──► native.contextSearch(text, k=3)  [Rust, local]
                                   │
                                   └─► POST /meetings/{room}/context-snippets {query, snippets[]}
                                                 │  (server che secret lần 2, cap kích thước)
                                                 ├─ Redis  room:{id}:ctx  (TTL 2h, theo hash query + bản mới nhất)
                                                 └─ Postgres assistant.room_context_snippets (dedup, ≤ 40/room, cho summary)

suggestion worker ── KnowledgeRetriever = Composite(ServiceRetriever[docs workspace],
                                                    RoomContextRetriever[Redis, chờ tối đa ~800 ms snippet của đúng turn,
                                                                         không có thì dùng bộ mới nhất])
```
- **Gợi ý (pill):** không đổi engine, chỉ wiring retriever mới. Stage `decide` chạy trước `retrieve` (~1 s) nên snippet từ Mac thường đến kịp. Citation chip hiện `src/foo.rs:120-160`.
- **WarpBot ask:** `External.tsx` gọi `contextSearch(question + 2 turn gần nhất)` rồi gửi kèm `localContext: snippets[]` trong body `/ask` (pill vẫn không gọi API, vẫn relay qua `External.tsx`). Chat service gộp với docs workspace.
- **Summary / follow-up:** summary service đọc `assistant.room_context_snippets` (xếp theo số lần được dùng) thành block "Project context referenced during the meeting" (≤ ~6k ký tự) để follow-up nêu được file/module cụ thể. Xoá theo room như dữ liệu meeting khác.
- Trình duyệt thường (không có `warptalkNative`): tính năng ẩn.

### 1.4 Lọc file
- Matcher `.gitignore` tự viết (Rust, có test): `.gitignore` lồng nhau, `.git/info/exclude`, `!` phủ định, `/` neo gốc, `**`; **không cần binary `git`** (máy tester sạch có thể chưa có Xcode CLT). Thêm `.warptalkignore` cho user tự loại.
- Luôn bỏ thư mục: `.git node_modules target dist build out .next .nuxt vendor Pods DerivedData __pycache__ .venv venv .gradle .idea coverage`.
- Bỏ binary: theo đuôi (ảnh, font, media, archive, `.so/.dylib/.a/.o`, `.wasm`, `.pdf`…) + dò byte NUL trong 8 KB đầu. Bỏ file minified (dòng > 1000 ký tự), lockfile (`*.lock`, `package-lock.json`, `pnpm-lock.yaml`).
- Giới hạn: ≤ 256 KB/file, ≤ 5 000 file, ≤ 20 MB text mỗi folder (vượt thì index theo thứ tự ưu tiên: README/docs → source → còn lại, và báo trên UI số file bị bỏ).
- Chunk: code theo khối dòng ~60–80 dòng, cắt ở dòng trống/khai báo cấp cao, overlap 10 dòng; markdown theo heading. Mỗi chunk mang `path`, `line_start..line_end`, `lang`.

### 1.5 Riêng tư / secrets
1. **Không bao giờ đọc**: `.env*` (trừ `.env.example`), `*.pem *.key *.p12 *.pfx *.keystore *.jks id_rsa* id_ed25519*`, `.npmrc .netrc .pgpass`, `credentials*.json`, `secrets.*`, `*.tfstate*`, `kubeconfig`, thư mục `.ssh .aws .gnupg`.
2. **Che trong nội dung** trước khi embed (Rust, trên Mac): AWS key, `sk-…`/`sk-proj-…`, `ghp_/gho_/github_pat_`, `xox[abp]-`, Stripe `sk_live_`, JWT `eyJ…`, khối `-----BEGIN … PRIVATE KEY-----`, connection string có mật khẩu (`postgres://u:p@`), dòng dạng `(api_?key|secret|token|password)\s*[:=]\s*"…"` (≥ 8 ký tự), chuỗi entropy cao ≥ 32 ký tự → `[REDACTED]`.
3. **Server che lần 2** cùng bộ regex khi nhận snippet / embed (defense in depth), đặt ở `assistant` (`safety.rs` đã có hạ tầng tương tự).
4. Cái gì rời máy: **chỉ** top-k snippet (đã che secret) theo turn → Redis (TTL) + tối đa 40 snippet/room trong Postgres. Không gửi đường dẫn tuyệt đối.
5. UI Settings có "Xem trước những gì được gửi" (danh sách file được index / bị loại + lý do) và nút xoá index.
6. Snippet chỉ đi vào prompt LLM đã có sẵn của suggestion/WarpBot/summary, nên tuân theo `externalLlmAllowed` như transcript.

### 1.6 Cập nhật khi file đổi
- Swift dùng **FSEvents** trên folder đang gắn với meeting (debounce 2 s) → gọi `ContextIndex.sync(changedPaths)`; Rust so `mtime+size`, đọc lại, chunk lại, chỉ embed chunk có hash mới, xoá chunk của file đã xoá.
- Ngoài ra full rescan nhẹ (chỉ stat) khi gắn folder vào meeting và khi app mở.
- Không watch khi không có meeting dùng folder (tránh tốn pin).

## 2. Thay đổi theo crate / app

| Nơi | Thay đổi |
|---|---|
| `crates/pipeline/copilot-core` | Module `context`: walker + matcher `.gitignore` tự viết, filter, redact (kernel), chunker, store file, BM25 + vector tuỳ chọn do Swift cung cấp. API UniFFI: `ContextIndex::open(root, cache_dir)`, `sync(paths?) -> SyncReport`, `search(text, k) -> Vec<ContextSnippet>`, `stats()`, `excluded()`, `clear()`. |
| `crates/modules/assistant` | Migration `assistant.room_context_snippets`; routes `POST /meetings/{room}/context-snippets`, `PUT /meetings/{room}/context` (label); `ask` nhận `localContext`; summary đọc snippet; redact server-side; port `RoomContextStore` (Redis + PG adapter). |
| `crates/shared/ai-plane` | `CompositeRetriever` + `RoomContextRetriever` (wiring cho cả api và worker). |
| `apps/api`, `apps/worker` | Wiring retriever composite + store. |
| `apps/macos` | `NSOpenPanel` (chỉ chọn thư mục), lưu folder list (path + bookmark để tương lai bật sandbox), FSEvents watcher, bridge methods `contextFolders/addContextFolder/removeContextFolder/attachContext/contextSearch/contextStatus`, cập nhật `BRIDGE.md`. |
| `apps/web` (v2) | Settings "Project folders"; chip chọn folder trong pill + `External.tsx` (gọi `contextSearch` mỗi turn final, đẩy snippet, kèm `localContext` vào ask); citation chip trong pill. |

Không sandbox nên không cần security-scoped bookmark để đọc; macOS vẫn hỏi TCC một lần nếu folder nằm trong Documents/Desktop/Downloads (chọn qua NSOpenPanel thì được cấp). Vẫn lưu bookmark để sau này bật sandbox không phải làm lại.

## 3. Quyết định đã chốt
- RAG trên máy, chỉ gửi đoạn liên quan (user chọn 2026-12-03).
- Không thêm dependency: tự viết matcher `.gitignore` và bộ che secret (không regex), đặt bộ che secret ở `warptalk-kernel` (`secrets.rs`) để Mac (copilot-core) và server (assistant) dùng chung.

## 4. Test & tiêu chí xong
- `copilot-core`: test filter (gitignore, binary, size, secret files), redact, chunk dòng, sync tăng dần (sửa/xoá file), search.
- `assistant`: integration test (Postgres/Redis local) cho context-snippets (store, dedup, cap 40, workspace filter), ask với `localContext`, summary có block project context, retriever composite chờ snippet đúng turn.
- E2E trên app macOS + dev stack (`:8090`, `:3000`): chọn folder WarpTalk, meeting thử bằng suggestion test mode, thấy gợi ý có citation file, WarpBot trả lời theo code, summary nhắc file.

## 5. Khác với đề xuất khi làm (2026-12-03)
- **Server lưu snippet trong Postgres, không dùng Redis.** Hai bảng `assistant.room_context` (nhãn folder của room) và `assistant.room_context_snippets` (migration `0060_room_context.sql`, tối đa `MAX_PER_ROOM` snippet mỗi room, cũ nhất bị xoá). Snippet còn đó khi API restart, và summary chạy sau meeting vẫn đọc được.
- **Store và retriever nằm trong crate `assistant` (`src/context/`)**, không tách crate mới. Worker ghép `CompositeRetriever` (tài liệu + snippet gần đây của room) cho suggestion. Summary/follow-up đọc `all(room)`.
- **WarpBot trên API giữ retriever cũ.** Mỗi câu hỏi tự mang `localContext` (≤4 snippet do Mac tìm cho câu hỏi + 2 lượt nói gần nhất). Server làm sạch lại rồi trích dẫn với kind `project_file`, nhãn `path:Lx-Ly`.
- **Folder lưu bằng đường dẫn thường, không dùng security-scoped bookmark** (app không sandbox). File: `~/Library/Application Support/WarpTalk/context/folders.json`, index: `context/index/`.
- **Embedding trên máy dùng `NLContextualEmbedding`** (Apple, chữ Latin). Nếu chưa có model thì chỉ tìm theo từ khoá (Settings ghi "keyword search only").
- **UI:** chọn folder trong pill (cạnh chọn ngôn ngữ). Quản lý folder ở Settings → Preferences → "Project folders": thêm/xoá, số file/chunk/embedded, danh sách file bị loại kèm lý do. WarpBot trong pill hiện chip file nguồn.
