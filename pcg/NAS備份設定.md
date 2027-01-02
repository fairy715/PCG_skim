# 讓柴柴信直接備份到 NAS：給 IT 的設定步驟

同事在「設定 → 帳號與信箱 → 自動備份 → 存到 NAS…」填三格：位址、帳號、密碼。
程式走 WebDAV（HTTPS），不需要 SMB，也不用在同事的電腦裝 NAS 的軟體。

這份步驟是照原廠說明寫的，**還沒有在公司的 NAS 上試過**。請先拿一台試，再開放給大家。

## 兩個牌子都要做的事

1. **憑證。** 程式只接受 HTTPS，而且 Windows 要信任那張憑證。NAS 出廠的自簽憑證不行，
   畫面會說「這台電腦不信任 NAS 的憑證」。二選一：
   - 給 NAS 一個公司網域的名稱（例如 `nas.公司網域`），裝公司或公開機構發的憑證；
   - 把簽那張憑證的根憑證，用群組原則裝到大家電腦的「受信任的根憑證授權單位」。

   位址要用憑證上的名稱，不能用 IP（除非憑證上有寫那個 IP）。
2. **每個人自己的帳號和自己的資料夾。** 備份沒有加密，裡面是整個信箱。每個人只能進自己的資料夾，
   不要讓一群人共用一個看得到全部的資料夾。
3. **容量。** 第一次大約是信箱的大小，之後每天只傳新增的。會保留最近 7 天各一份、加上 5 週各一份，
   沒有變的內容只存一次。建議替每個人設配額。
4. **資源回收筒。** 程式會自己刪掉過期的備份。如果那個共用資料夾開了資源回收筒，刪掉的會留在裡面占空間，
   請關掉，或設定自動清空。（WebDAV 刪除的檔案會不會進回收筒，還沒有在 NAS 上確認。）
5. **位址要直接連到 NAS。** 中間有反向代理時，要確認它會改寫 WebDAV 的 `Destination` 標頭，不然第一次備份就會失敗。
6. **不要自動清除這個資料夾**，也不要改裡面的檔名。

## Synology（DSM 7）

1. 套件中心安裝「WebDAV Server」。
2. 打開 WebDAV Server → 設定 → 勾「啟用 HTTPS」。預設連接埠是 5006，可以改。**不要勾 HTTP。**
3. 控制台 → 安全性 → 憑證：裝好憑證，並指定給 WebDAV Server 使用。
4. 給同事的帳號開 WebDAV Server 的使用權限，以及自己資料夾的讀寫權限。
5. 給同事的位址：`https://NAS名稱:5006/資料夾`。

來源：[WebDAV Server](https://kb.synology.com/en-global/DSM/help/WebDAVServer/webdav_server?version=7)、
[用 WebDAV 存取 NAS](https://kb.synology.com/en-us/DSM/tutorial/How_to_access_files_on_Synology_NAS_with_WebDAV)

## QNAP（QTS 5）

1. 控制台 → 網路與檔案服務 → Win/Mac/NFS/WebDAV → WebDAV → 啟用 WebDAV。
   （4.5 版在：控制台 → 應用程式 → Web 伺服器 → WebDAV。）
2. 設定 HTTPS 的連接埠。
3. 權限選「共用資料夾權限」，就照資料夾原本的讀寫權限；選「WebDAV 權限」要再逐一設定每個資料夾。
4. 裝好憑證並啟用安全連線（HTTPS）。
5. 給同事的位址：`https://NAS名稱:連接埠/資料夾`。

來源：[Configuring WebDAV settings](https://docs.qnap.com/operating-system/qts/5.1.x/en-us/configuring-webdav-settings-CDDF133D.html)、
[Enabling WebDAV（4.5）](https://docs.qnap.com/operating-system/qts/4.5.x/en-us/GUID-CDDF133D-8FCD-431B-8261-A3A86780A356.html)

## 試的時候看什麼

| 畫面上說 | 通常是 |
| --- | --- |
| 帳號或密碼不對 | 密碼錯，或帳號沒有 WebDAV 的使用權限 |
| 不是可以使用的 NAS 資料夾 | 位址打錯、連接埠是 NAS 管理網頁的、或 WebDAV 沒有開 |
| 不信任 NAS 的憑證 | 自簽憑證，或位址和憑證上的名稱不同 |
| 沒有權限使用這個資料夾 | 帳號對那個資料夾只能讀 |
| 沒有全部存好 | 空間或這個帳號的配額用完了 |
| 連不到 NAS | 網路不通、防火牆擋住連接埠、NAS 關機 |

詳細原因在同事電腦的 `skim-backup.log`（和信件資料同一個資料夾），裡面沒有密碼。

請在兩個牌子各試一次：第一次備份、立即備份一次、在另一台電腦「從 NAS 還原」、傳到一半拔網路線再接回去。
