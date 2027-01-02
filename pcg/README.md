# Shiba Mail（柴柴信）

![Shiba Mail：信太多看不完？柴柴幫你收、幫你讀。](promo.jpg)

Shiba Mail（原名 PCG Mail，1.0.41 起改名）是公司內部使用的郵件程式，以開源的 [Skim](https://github.com/nikserg/skim)（MIT 授權）為基礎修改而成。保留了 Skim 精簡、快速、可離線使用的特點，再加上公司環境需要的功能。

**下載**：到 [Releases](https://github.com/fairy715/pcg_skim/releases/latest) 下載最新版的 `Shiba.Mail_x.y.z_x64-setup.exe`（一般安裝）或 `.msi`（IT 大量部署）。`setup.exe` 裝在自己的帳號底下，不需要系統管理員權限；`.msi` 裝到 Program Files，需要管理員權限。之後的新版會自己下載，在程式沒有人用的時候安裝；連不到 GitHub 的公司網路會改從內部位置取得。

各版本的變更見 [CHANGELOG.md](CHANGELOG.md)。

## 和原版 Skim 的差別

### 收信

- **POP3 收信**：新增帳號時可選 IMAP 或 POP3。POP3 會把郵件下載到這台電腦；已讀、封存、刪除只記錄在本機。伺服器上的信要留多久可以在「設定 → 帳號 → 伺服器上的信」選（不保留、7、14、30、90 天或永遠保留），@pci.co.id 與 @pouchen.com 帳號預設 14 天，其他帳號預設永遠保留。沒收下來的信不會從伺服器刪除。每 3 分鐘檢查一次新信。
- **Office 365／Outlook.com**：新增帳號時按「用 Microsoft 登入」，在微軟頁面登入即可，收信預設走 IMAP，在「進階」選 POP3 則走 POP3（公司信箱的 IMAP 被關閉時也會自動改走 POP3），寄信走 SMTP（Microsoft 已關閉帳號密碼的 POP3／IMAP 登入，所以 Office 365 只能用這個方式）。應用程式註冊在 Microsoft Entra，識別碼放在 GitHub secret `SKIM_MICROSOFT_CLIENT_ID`，建置時寫入程式。公司若設定第三方程式需管理員核准，請 IT 在登入畫面用管理員帳號登入並勾選「代表組織同意」，一次涵蓋 IMAP、POP 與 SMTP 權限（IMAP.AccessAsUser.All、POP.AccessAsUser.All、SMTP.Send）。
- **一律加密連線**：POP3 使用 995 埠（TLS），或在其他埠先升級為 STLS；伺服器不支援加密就拒絕連線，密碼不會以明文送出。
- **winmail.dat 自動拆開**：Outlook 寄出的 `winmail.dat`（TNEF 格式）會自動還原成裡面的原始附件與內文。只拆開確實標明為 winmail.dat 的附件。
- **公司憑證**：所有連線（郵件伺服器、AI、自動更新）都信任 Windows 憑證存放區，公司自建的 CA 不需另外設定。

### 匯入舊郵件（PST、MBOX、EML）

- 在「設定 → 帳號 → 匯入郵件檔（.pst、.mbox、.eml）」選擇檔案，會建立一個本機的封存帳號，保留原本的資料夾結構與附件。
- **Thunderbird、Windows Live Mail**：按「匯入郵件資料夾」，選 Thunderbird 的郵件資料夾（例如 `Mail\Local Folders` 或 `ImapMail\伺服器名稱`）或 Windows Live Mail 的存放資料夾，裡面的 mbox 檔與 .eml 檔會依原本的資料夾分好匯入；Thunderbird 已刪除但尚未壓縮的信不會匯入。
- 支援 20 GB 以上的大檔；匯入在背景進行，可以隨時停止，下次開啟程式會從中斷處繼續。
- PST 裡的**聯絡人與通訊群組**會一併匯入通訊錄。
- 封存帳號只存在本機，不會連線到任何伺服器。

<img src="screenshots/settings-pst-import.png" alt="設定頁的 PST 匯入進度" width="560">

### 通訊錄

- 左側選單的「聯絡人」：新增、編輯、搜尋聯絡人，建立群組。
- 寫信時，收件人欄位會先建議通訊錄裡的人和群組；選群組會一次帶入全部成員。
- **公司通訊錄（LDAP／AD）**：收件人欄輸入兩個字以上，也會列出公司通訊錄裡的同事。@pci.co.id 與 @pouchen.com 帳號會自動連上，其他帳號可在「設定 → 帳號 → 公司通訊錄」設定。只在加密連線下登入，伺服器不支援加密就不會使用。
- 在郵件上可以一鍵把寄件人加入通訊錄。
- 匯入 vCard（.vcf，含 Outlook 匯出的舊格式）或 CSV；匯出為 vCard。
- 匯入時遇到已有的聯絡人，只會補上缺少的資料，不會改掉原本的姓名或電話。

<img src="screenshots/contacts-list.png" alt="通訊錄清單" width="270"> <img src="screenshots/contacts-edit.png" alt="編輯聯絡人" width="270"> <img src="screenshots/contacts-group.png" alt="編輯群組" width="270">

### 讓 Claude 讀取、整理郵件（Claude 連接器）

就像 Claude 可以連結 Gmail，Shiba Mail 也能當 Claude 的連接器。接上之後，在 Claude 裡直接說：

- 「上週供應商有沒有回覆交期？」
- 「幫我整理這週未讀的客訴信，列出要我處理的事」
- 「替這封信擬個回覆，語氣客氣一點」
- 「把這週的廣告信都封存」「供應商的報價信都移到『報價』資料夾」

<img src="screenshots/settings-claude.png" alt="設定「AI 助理」裡的 Claude 區塊" width="560">

#### 怎麼開啟（Claude 桌面版／Cowork）

1. 先在這台電腦安裝並登入 [Claude 桌面版](https://claude.ai/download)。
2. 開啟 Shiba Mail，按左下角的「設定」（旁邊是你信箱第一個字母的圓圈），選左邊的「AI 助理」，展開「進階：讓 Claude 桌面版讀取郵件」。
3. 打開「讓這台電腦上的 Claude 讀取我的郵件」。
4. 想讓 Claude 幫你分類、封存，再打開「也讓 Claude 幫我整理郵件」（不打開的話，Claude 只能讀信與擬草稿）。
5. 按「加入 Claude 桌面版」。
6. 完全結束 Claude（連同系統匣裡的圖示）再重新開啟，Claude 的連接器（工具）清單裡就會出現 **shiba-mail**。
7. 第一次使用時 Claude 會詢問是否允許使用工具，選「允許」。

**Claude Code**：在第 5 步改按「複製設定指令」，貼到終端機執行。

#### Claude 能做什麼、不能做什麼

| 可以 | 不可以 |
|---|---|
| 列出帳號與資料夾、搜尋郵件、讀信與整串對話、讀附件內容（PDF、Word、Excel 等） | 寄信（草稿一定由你按寄出） |
| 擬草稿：在 Shiba Mail 開成寫信視窗，由你修改後自己寄出 | 刪信，或把信移到垃圾桶、垃圾郵件、寄件備份、草稿 |
| 打開「整理」後：標示已讀／未讀、加星號、封存、分到資料夾（可建立新資料夾），預設以整串對話為單位 | 動到其他電腦或別人的信箱 |

- 整理動作和你在 Shiba Mail 裡按按鈕一樣：先在本機生效，再同步到伺服器；做錯了可以請 Claude 移回來或改回未讀。
- 連接器只在這台電腦上執行，不開網路連接埠；只有在你問 Claude 問題時，相關郵件內容才會送給 Claude。關掉開關後立即生效。
- 郵件內容可能是陌生人寫的，Claude 只會把它當成要閱讀的內容，不會照信裡的指示做事。
- 原本內建的 AI 功能（摘要、翻譯、問信件內容、AI 撰寫等）完全不變，兩者各自獨立。

#### 像同事助理一樣，每天幫你整理

在 Claude 桌面版或 Cowork 建一個排程工作，例如每個工作日早上 8 點，內容寫：

> 用 shiba-mail 看昨天下午到現在的新郵件，分成「需要我回覆」「待辦」「僅供參考」三類列出重點；需要回覆的先擬好草稿；廣告與系統通知封存；客戶的信加星號。

規則用平常說話的方式寫就好，想調整隨時改這段話。Shiba Mail 要開著（開機自動啟動、縮在系統匣即可），郵件才會是最新的。

### 其他

- **名稱與資料位置**：程式名稱是 Shiba Mail，吉祥物是戴郵差帽的柴犬「柴柴」。名稱、資料與密碼都和原版 Skim 分開存放。資料放在 `%LOCALAPPDATA%\com.pcg.mail`；密碼與 API 金鑰存在 Windows 認證管理員（名稱為「PCG Mail」），不會寫進資料庫或設定檔。這兩個內部名稱沿用舊名，改名後資料、密碼與自動更新都不受影響。
- **從 PCG Mail 升級**：安裝 Shiba Mail（或由舊版自動更新）時，會先靜默移除舊的「PCG Mail」程式，再裝到新的資料夾；信件、帳號、密碼與設定原樣保留，開始功能表與桌面捷徑會換成新名稱。
- **語言**：新增繁體中文與印尼文（原版已有英文、簡體中文等 11 種）。
- **AI 功能**：保留原版全部選項，包括 Anthropic、OpenRouter，以及任何相容 OpenAI 的端點（例如公司內部架設的模型）。
  - Anthropic 可選 Claude Sonnet 5.5（預設）、Opus 5.5、Haiku 5.5。
  - 「自訂」端點會自動列出可用模型：本機 Ollama 列出已安裝的模型；Groq、OpenAI 等雲端服務填入網址與 API 金鑰後列出該服務的模型，點一下即可選用。例如 Groq 的網址是 `https://api.groq.com/openai/v1`。
- **自動更新**：從本 repo 的 Releases 取得新版，連不到時改從公司內部位置取得；更新檔一律有簽章驗證。

## 開發與發版

- 開發環境、建置與 CI 檢查見 [CONTRIBUTING.md](../CONTRIBUTING.md)；修改原則見 [CLAUDE.md](../CLAUDE.md)。
- **發新版**：
  1. 在 [CHANGELOG.md](CHANGELOG.md) 最上面加一節 `## x.y.z（日期）`，寫這版的變更。這一節會成為 Release 頁面的說明；沒寫的話發版會停下來。
  2. 把 `package.json`、`src-tauri/Cargo.toml`、`src-tauri/Cargo.lock`、`src-tauri/tauri.conf.json` 裡的版本號改成新版本。
  3. 合併到 main，就會自動建置、簽章並發佈到 Releases，不需要手動推標籤。
- 自動更新的簽章私鑰（`TAURI_SIGNING_PRIVATE_KEY` 和 `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`）應放在 GitHub 的 **release 環境**，不要放在一般的 repository secret，這樣只有 main 分支的發版流程拿得到，別的分支改了流程也簽不了章。設定一次就好：
  1. Settings → Environments → `release`（第一次發版後會自動出現，也可以先按 New environment 建立）。
  2. Deployment branches and tags 選 **Selected branches and tags**，只加 `main`。
  3. 在這個環境的 Environment secrets 加上上面兩個 secret，再到 Settings → Secrets and variables → Actions 把同名的 repository secret 刪掉。
- 測試用郵件伺服器：`scripts/pcg-mail-test-server.sh`（只能在可拋棄的測試環境使用）。

## 授權

沿用原專案的 [MIT 授權](../LICENSE)。測試用的 PST 檔來自 java-libpst（Apache License 2.0），見 `src-tauri/tests/fixtures/`。
