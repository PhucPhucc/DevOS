# Hướng dẫn chuẩn bị & bàn giao Phase 8 trên Windows 11 x64

Tài liệu này tổng hợp checklist chuẩn bị môi trường từ lúc clone repo trên **Windows 11 x64** và **Prompt bàn giao** để dán trực tiếp vào Antigravity trên Windows bắt đầu **Phase 8 (Native Windows Preview)**.

---

## Phần 1: Các bước chuẩn bị trên Windows 11 trước khi bắt đầu Phase 8

> **Lưu ý quan trọng**: Chạy toàn bộ quá trình phát triển dưới **tài khoản người dùng chuẩn (regular user)**, không mở IDE/terminal dưới quyền Administrator (trừ lúc cài đặt công cụ hệ thống qua `winget`/Visual Studio Installer), đúng nguyên tắc bảo mật trong [AGENTS.md](../AGENTS.md) và cổng nghiệm thu trong [ROADMAP.md](ROADMAP.md).

### Bước 1: Cài đặt công cụ nền tảng (PowerShell)

1. **Git for Windows** (bật hỗ trợ đường dẫn dài):

   ```powershell
   winget install --id Git.Git -e
   git config --global core.longpaths true
   ```

   *(Repo đã có [.gitattributes](../.gitattributes) ép `eol=lf`, nên bạn không cần lo `core.autocrlf` làm hỏng SHA-384 checksum của SQLx migrations).*

2. **Visual Studio 2022 C++ Build Tools + Windows 11 SDK** *(bắt buộc cho Rust MSVC, Tauri 2 và biên dịch C của `sqlx` `sqlite-bundled`)*:

   ```powershell
   winget install --id Microsoft.VisualStudio.2022.BuildTools -e --override "--wait --passive --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
   ```

   *(Nếu đã có Visual Studio 2022, mở **Visual Studio Installer** và đảm bảo đã tích chọn **Desktop development with C++** + **Windows 11 SDK**).*

3. **Microsoft Edge WebView2 Runtime**:
   - Đã cài sẵn mặc định trên Windows 11 x64 (Tauri 2 dùng WebView2 thay cho WebKitGTK trên Linux).

4. **Rust (`rustup`)**:

   ```powershell
   winget install --id Rustlang.Rustup -e
   ```

   - Đóng mở lại PowerShell, kiểm tra target mặc định là `x86_64-pc-windows-msvc`:

     ```powershell
     rustup default stable-x86_64-pc-windows-msvc
     ```

   - Khi đứng trong thư mục repo, tệp [rust-toolchain.toml](../rust-toolchain.toml) sẽ tự động kích hoạt `stable` kèm `rustfmt` và `clippy`.

5. **Bun (`v1.3.14`+)** *(theo cấu hình trong [package.json](../package.json))*:

   ```powershell
   powershell -c "irm bun.sh/install.ps1 | iex"
   ```

6. **NSIS** *(khuyến nghị cài sẵn để đóng gói bộ cài Windows per-user `*-setup.exe` phục vụ exit gate Phase 8 mà không cần mạng lúc build)*:

   ```powershell
   winget install --id NSIS.NSIS -e
   ```

7. **Python 3.12 & `uv`** *(dùng cho `graphify` và các script Python trong UI skills)*:

   ```powershell
   winget install --id Python.Python.3.12 -e
   winget install --id astral-sh.uv -e
   ```

8. **Ít nhất 1 trình soạn thảo mã nguồn trên Windows** (VS Code, Antigravity, Cursor hoặc Zed) để test thực tế tính năng **Open in editor** ở cổng nghiệm thu Phase 8.

---

### Bước 2: Clone repo & kiểm tra nhanh Frontend trên Windows

Mở PowerShell mới (để nhận đủ `PATH`), clone repo và chạy thử tầng Frontend:

```powershell
git clone <github-repo-url> DevOS
cd DevOS

# Cài dependencies đúng lockfile
bun install --frozen-lockfile

# Kiểm tra ngay tầng Frontend (sẽ PASS 100% trên Windows trước cả khi sửa Rust)
bun run lint
bun run typecheck
bun run test
bun run build
```

> **Lưu ý**: Tại thời điểm vừa clone xong, lệnh `cargo check` trong `src-tauri/` **chắc chắn sẽ báo lỗi biên dịch trên Windows** vì [Cargo.toml](../src-tauri/Cargo.toml) hiện đang khai báo trực tiếp các crate Linux (`gtk`, `landlock`, `rustix`, `zbus`, `intel-gpu-perf`). Đây là trạng thái bình thường — việc tách `#[cfg(target_os = "linux")]` / `#[cfg(windows)]` chính là lát cắt đầu tiên của Phase 8.

---

### Bước 3: Cài đặt lại bộ Skills giống hệt máy Linux

Trên máy Linux đang dùng **1 global skill (`graphify`)** và **5 workspace UI/React skills** trong `.agents/skills/` (đã được ignore sẵn trong [.gitignore](../.gitignore)). Chạy các lệnh sau ngay tại thư mục gốc `DevOS`:

1. **Cài `graphify` CLI + đăng ký global skill cho Antigravity trên Windows**:

   ```powershell
   uv tool install graphifyy
   graphify install --platform antigravity-windows
   ```

   *(Dùng đúng `--platform antigravity-windows` để chỉ cài skill vào thư mục cấu hình toàn cục của Antigravity mà không ghi thêm tệp thừa vào repo, vì `AGENTS.md` đã có sẵn mục `## graphify`).*

2. **Cài 5 workspace skills vào `.agents/skills/`**:

   ```powershell
   bunx skills add Leonxlnx/taste-skill -y
   bunx skills add nextlevelbuilder/ui-ux-pro-max-skill -y
   bunx skills add vercel-labs/agent-skills -y
   ```

   *(Lệnh trên khôi phục đủ 5 skills: `design-taste-frontend`, `ui-ux-pro-max`, `vercel-composition-patterns`, `vercel-react-best-practices`, `web-design-guidelines`).*

3. **Kiểm tra sạch Git trước khi mở Antigravity**:

   ```powershell
   git status
   ```

   Kết quả phải báo `nothing to commit, working tree clean`.

---

### Bước 4: Mở dự án bằng Antigravity trên Windows & dựng Knowledge Graph

1. Mở thư mục `DevOS` trong **Antigravity** trên Windows.
2. *(Khuyến nghị)* Gõ `/graphify` một lần (hoặc chạy `graphify update .` nếu chỉ trích xuất AST code) để tạo cục bộ `graphify-out/graph.json` (đã nằm trong `.gitignore`), giúp Antigravity tra cứu kiến trúc nhanh theo quy tắc trong [AGENTS.md](../AGENTS.md).
3. Bật kèm `/plan` (hoặc `/boost` nếu muốn lập kế hoạch sâu và kiểm chứng đa chiều, hoặc `/grill-me` nếu muốn chốt từng quyết định thiết kế qua hỏi–đáp) rồi dán Prompt ở Phần 2.

---

## Phần 2: Prompt bàn giao cho Antigravity trên Windows

Sao chép nguyên khối dưới đây và gửi vào phiên chat mới trên Antigravity (Windows 11):

````markdown
Chúng ta bắt đầu **Phase 8 (Native Windows Preview)** của dự án **DevOS** trực tiếp trên máy **Windows 11 x64**.

### Bối cảnh hiện tại
- Repo vừa được hoàn tất, review và đồng bộ từ máy Linux (Fedora 44 / Wayland) ở nhánh `main` (bao gồm Phases 0–7 và System Monitoring S1–S5.2: `52` lệnh IPC trong `devos-main`, `36` `ErrorCode`, SQLite migrations `0001`–`0009`, `.gitattributes` cố định `LF`).
- Tầng Frontend (`bun run lint`, `bun run typecheck`, `bun run test`, `bun run build`) đã sẵn sàng, nhưng tầng Rust (`src-tauri/`) hiện gắn trực tiếp các crate và adapter đặc thù Linux (`gtk`, `landlock`, `rustix`, `zbus`, `intel-gpu-perf`, `PidFd`, `/proc`, `/sys`, GIO desktop entries, GTK `MessageDialog`, D-Bus, Unix sockets) nên chưa biên dịch được trên `x86_64-pc-windows-msvc`.

### Yêu cầu tuân thủ nghiêm ngặt trước khi viết code
1. Đọc đầy đủ `AGENTS.md`, `README.md`, `docs/VISION.md`, `docs/PRD.md`, `docs/ROADMAP.md`, `docs/ARCHITECTURE.md`, `docs/DESIGN_SYSTEM.md`, `docs/DESKTOP_UI_GUIDELINES.md`, `docs/DATABASE.md`, `docs/SECURITY.md`, `docs/PERMISSIONS.md`, `docs/LINUX_INTEGRATION.md`, `docs/PROCESS_MANAGEMENT.md`, cùng `docs/modules/00-foundation.md`, `docs/modules/01-overview.md`, `docs/modules/02-workspace.md` và `docs/modules/08-integrations.md`.
2. Nếu `graphify-out/graph.json` tồn tại, luôn dùng `graphify query` / `path` / `explain` / `section` trước khi grep hay đọc mã nguồn thô theo quy tắc trong `AGENTS.md`.
3. Tuân thủ mục tiêu và Exit Gate của **Phase 8** trong `docs/ROADMAP.md`:
   - **Deliverable**: *"Proposed native Windows preview, beginning with the shell, settings, and Workspace"*
   - **Exit gate**: *"Install and open as a standard user on Windows 11 x64, register a project, open it in an editor, and verify persistence after restart"*
   - Không giả lập dữ liệu giả (mock metrics) hoặc tạo placeholder gây hiểu nhầm là tính năng đang hoạt động cho các module Linux-only / chưa hỗ trợ trên Windows; mọi module hoặc capability chưa có native Windows adapter phải trả về trạng thái `unavailable` / `unsupported` trung thực, rõ lý do hoặc ẩn/khóa đúng chuẩn kiến trúc được duyệt.
   - Giữ vững các bất biến bảo mật: không chạy quyền Admin/root, không mở shell tổng quát từ renderer, không dùng shell interpolation khi mở editor, xác thực chặt mọi IPC payload trong Rust, giữ nguyên migrations `0001`–`0009` bất biến (chỉ thêm migration mới nếu thật sự cần và được duyệt), và dùng xác nhận native cho thao tác hủy đăng ký project.

### Quy trình thực hiện (bắt đầu từ Bước 1 — DỪNG LẠI CHỜ TÔI DUYỆT PLAN)
Theo đúng `AGENTS.md` và `docs/ROADMAP.md` (*"Phase 8 will start after approval of its implementation plan"*), **chưa sửa code ngay** mà hãy khảo sát read-only codebase và môi trường Windows hiện tại, sau đó trình bày **Kế hoạch triển khai Phase 8 chi tiết** chia thành các vertical slices / checkpoints rõ ràng để tôi duyệt, bao gồm:

1. **Phân tách kiến trúc đa nền tảng (`cfg(target_os = "linux")` vs `cfg(windows)`) trong `src-tauri/`**:
   - Danh sách chính xác các dependencies trong `src-tauri/Cargo.toml` chuyển sang `[target.'cfg(target_os = "linux")'.dependencies]` và các dependencies tối thiểu cần cho Windows (ví dụ Win32 API / ACL / Dialog / File ID nếu cần, giải thích rõ lý do từng crate trước khi thêm).
   - Giữ nguyên không suy suyển hành vi Linux hiện có (`--devos-git-status-worker`, `--devos-service-shim`, Landlock, `PidFd`, GTK/GIO) dưới `#[cfg(target_os = "linux")]`.
   - Cách xử lý hợp đồng `52` lệnh IPC và `devos-main` capability trên Windows (giữ typed IPC thống nhất, trả về trạng thái `unavailable` / lỗi typed trung thực cho các lệnh chưa hỗ trợ trên Windows thay vì crash hoặc giả lập thành công).
2. **Thiết kế chi tiết cho các module cốt lõi của Phase 8 trên Windows 11 x64**:
   - **Shell & WebView2**: khởi tạo cửa sổ ẩn không nháy trắng (`#09090B`), CSP dev/prod nghiêm ngặt, chặn mở cửa sổ mới / điều hướng ngoài, phím tắt, đóng ứng dụng an toàn.
   - **Storage & Settings (`SQLx` + SQLite)**: đường dẫn dữ liệu chuẩn trên Windows (`%LOCALAPPDATA%`), kiểm tra quyền sở hữu / Windows DACL owner-only tương đương `0700`/`0600` (chống symlink/reparse point bất thường), giữ tương thích schema `0001`–`0009` và kiểm thử lưu/mở lại sau khi khởi động lại app.
   - **Workspace Registry, Root Identity, Git Status & Native Dialogs**:
     - Chọn thư mục native trên Windows và hộp thoại xác nhận native plain-text khi unregister project.
     - Định danh thư mục gốc ổn định trên NTFS/ReFS (ví dụ `ntfs:v1:...` hoặc volume serial + file ID + creation time, chống symlink/junction giả mạo và đường dẫn UNC/device nguy hiểm).
     - Đọc Git status an toàn trên Windows bằng `gix` trong worker tách biệt (giới hạn quyền/job object/timeout phù hợp trên Windows khi không có Landlock, báo trạng thái rõ ràng nếu không khả dụng).
   - **Editor Discovery & Launch trên Windows**: cơ chế phát hiện trình soạn thảo đã cài đặt trên Windows (App Paths / Registry / Start Menu `.lnk` hoặc cơ chế file-manager trust model tương đương trên Windows) và khởi chạy **shell-free** (truyền đường dẫn thư mục đã xác minh dạng mảng tham số trực tiếp, tuyệt đối không qua `cmd.exe /c` hay PowerShell).
   - **UX cho các màn hình ngoài phạm vi Phase 8 đầu tiên** (`Overview`, `Services`, `System`, `Containers`, `Linux`, `Profiles`): hiển thị rõ ràng phần nào đã hoạt động trên Windows Preview, phần nào chưa hỗ trợ trên Windows mà không gây crash hay hiểu lầm.
   - **Đóng gói & Kiểm chứng thực tế trên Windows 11 x64**: đóng gói bản cài đặt standard-user (NSIS/MSI), bộ unit tests + IPC tests + adapter fixtures trên Windows, smoke test cài đặt -> mở app -> đăng ký project -> xem Git status -> mở bằng editor -> khởi động lại kiểm tra persistence, và adversarial review cuối phase.
3. **Danh sách tệp dự kiến tạo mới / chỉnh sửa** (kèm đề xuất tài liệu đặc tả module mới, ví dụ `docs/modules/09-windows.md`), **rủi ro bảo mật trên Windows** và **tiêu chí nghiệm thu từng checkpoint**.

Sau khi tôi phê duyệt kế hoạch, chúng ta sẽ lần lượt code, viết test, chạy đầy đủ các cổng chất lượng (`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, `bun run lint`, `bun run typecheck`, `bun run test`, `bun run build`, đóng gói & smoke test trên Windows 11), cập nhật `graphify update .`, tài liệu và `docs/CHANGELOG.md`, rồi thực hiện adversarial review cho từng checkpoint cho đến khi hoàn thành trọn vẹn Exit Gate của Phase 8.
````
