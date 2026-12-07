# Sohbet geçmişi (chat history) içe aktarma: kök neden analizi

Kapsam: kod değiştirilmeden, salt okunarak yapılan analiz. İncelenen dosyalar: `crates/mirk-bridge/src/{session_importer,claude_export,providers,path_norm}.rs`, `crates/mirk-server/src/lib.rs`, `crates/mirk-store/src/lib.rs`, `apps/studio/public/app.js`.

**Sürüm notu.** Çalışma ağacı analiz sırasında başka ajanlar tarafından değiştiriliyordu (`session_importer.rs`, `claude_export.rs`, `path_norm.rs`, `mirk-server/src/lib.rs`, `mirk-store/src/lib.rs` hepsi `M` durumunda). Satır numaraları bu yüzden **HEAD = `e39ee6c` (v0.3.1)** sürümüne göredir. Çalışma ağacında (ÇA) farklı olan yerler ayrıca belirtildi. Repro'lar iki kopya üzerinde de çalıştırıldı:

- HEAD'in `git archive` kopyası,
- ÇA'nın o anki anlık görüntüsü.

ÇA'nın `cargo test -p mirk-bridge --lib -- session_importer claude_export` çıktısı 19/19 geçti.

**Kanıt türleri:**

- **[KOD]**: kod okuması.
- **[REPRO]**: bu analiz için yazılmış harness'in çıktısı (bkz. §5).
- **[GERÇEK]**: bu makinedeki gerçek bir Claude Code transkripti. Kaynak: `~/.claude/projects/-home-user-mirk/<uuid>.jsonl`, 316 satır, 1,38 MB. Bu dosyadan yalnız yapı bilgisi okundu.
- **[DOĞRULANMADI]**: dış aracın biçimi bu ortamda görülemedi. Bilinen davranışa dayanıyor.

---

## 1. Kaynak türüne göre akış haritası

```
UI (app.js)
 ├─ "↻ Sync" ───────────── POST /api/v1/external-sessions/scan {}            → scan_external_sessions_handler
 ├─ Provider probe / login / toggle ──────────────────────────────────────────→ import_allowed_local_sessions
 ├─ Daemon açılışı ──────────────────────────────────────────────────────────→ import_real_local_sessions_on_boot
 ├─ "Upload transcript" ─ POST /api/v1/external-sessions/import-raw (JSON, 2 MiB) → parse_raw_transcript_payload
 └─ Claude export kutusu ─ POST /api/v1/import/claude-export (ham gövde, 256 MiB) → parse_claude_export_bytes
                    │
                    ▼
 discover_default_local_agent_sessions()  (session_importer.rs:883)
   ├─ Claude Code : $CLAUDE_CONFIG_DIR|~/.claude/projects → scan_external_transcript_directory(ClaudeCode)
   │                 → collect_jsonl_files(derinlik 5) → take(50) → parse_claude_code_jsonl_file
   ├─ Codex       : $CODEX_HOME|~/.codex/{sessions,archived_sessions} → scan(...CodexCli) → parse_generic_agent_jsonl_file
   ├─ Gemini CLI  : ~/.gemini/tmp → scan(.jsonl, GeminiCli) + collect_json_chat_files("session-*"/"*chat*".json) take(30)
   │                 → parse_gemini_cli_json_file
   ├─ Antigravity : ~/.gemini/{antigravity,jetski}/brain → scan(...Antigravity) (stem "transcript" → üst-üst-üst klasör adı)
   └─ Cursor/AG IDE: <..>/User/workspaceStorage/*/state.vscdb take(20) → parse_ide_vscdb_readonly (ItemTable, LIMIT 1)
                    │
                    ▼
 persist_imported_session (server lib.rs:1905)
   is_external_session_linked? → atla
   tid = "th-ext-" + ext_id[alnum|-].take(20)
   thread varsa → HİÇBİR ŞEY YAPMA (return None)
   yoksa create_thread_full (INSERT OR IGNORE) + her tur için append_message (seq = MAX+1, updated_at = now)
                    │
                    ▼
 GET /api/v1/threads → list_threads: ORDER BY updated_at DESC LIMIT 200 (store lib.rs:368-369)
 GET /api/v1/threads/:id → list_messages: ORDER BY seq (tümü, sayfalama yok)
 UI: klasöre göre gruplama, sayfalama/"daha fazla" yok, mesajların tamamı tek seferde render
```

| Kaynak | Dosya biçimi (kodun beklediği) | Oturum kimliği | Klasör | Zaman damgası | Bilinen kayıplar |
|---|---|---|---|---|---|
| Claude Code | JSONL; `type` user/assistant, `message.content` dize veya blok dizisi | son görülen `sessionId` | son `cwd`'nin son parçası | satırdaki `timestamp` | §2 K4 |
| Codex | JSONL; `session_meta`/`response_item` zarfı veya eski düz `{"type":"message","role":...}` | `session_meta.payload.id`, yoksa dosya kökü | `payload.cwd` | satırdaki `timestamp` (eski biçimde yok, `now` kullanılıyor) | K5, K7, K10 |
| Gemini CLI | `{"sessionId","messages":[{type:user/gemini, content}]}` | `sessionId` | sabit `"gemini-projeleri"` | `messages[].timestamp` | K11 |
| Antigravity | `brain/**/transcript.jsonl` (genel ayrıştırıcı) | büyük-büyük üst klasör | `cwd`/`workspace` | satırdaki | [DOĞRULANMADI] |
| Cursor / AG IDE | `state.vscdb` `ItemTable` JSON dizisi `[{text}]` | `cur-`/`ag-` + çalışma alanı hash'inin 12 karakteri | `workspace.json` `folder` URI'si | yok (`now`) | K8 |
| Yükleme (raw) | JSON dizi/tek satırlık nesne veya JSONL | `imp-{ad 14 karakter}` (ÇA: `+8 hex`) | etkin klasör | yok | K9 |
| Claude app export | ZIP veya `conversations.json` | `ca-{uuid}` | `"Claude app"` | `created_at` | K15 |

---

## 2. Doğrulanmış kök nedenler

Önem dereceleri: **K** = kritik, **Y** = yüksek, **O** = orta, **D** = düşük.

### K1 [K]: Tekrar içe aktarma mevcut thread'i hiç güncellemiyor. Büyüyen oturumların yeni mesajları kayboluyor

- **Konum:** `mirk-server/src/lib.rs:1921-1934` (HEAD). ÇA'da aynı mantık var (`persist_imported_session`). Bağlantılı: `mirk-store/src/lib.rs:459` (`INSERT OR IGNORE`).
- **Kanıt [KOD]:** `existed` doğruysa fonksiyon `return None` döner. Mesaj eklenmez, başlık ve `resume_cmd` güncellenmez.
- **Kanıt [REPRO R10]:**
  1. İki turluk bir oturum içe aktarıldı.
  2. Dosyaya terminalde 2 tur daha eklendi.
  3. Yeniden içe aktarıldı. Sonuç `None` döndü ve thread'de hâlâ **2** mesaj var (dosyada 4 tur).
- **Etki:** Kullanıcı Claude Code, Codex veya Gemini'de bir oturuma devam ederse Mirk ilk taramadaki anlık görüntüde kalır. "Eksik mesajlar" şikâyetinin en olası birinci nedeni budur.

### K2 [K]: Tarama sınırı `take(50)` sıralamasız ve filtrelemeden ÖNCE uygulanıyor

- **Konum:** `session_importer.rs:832`. `collect_jsonl_files` (1287) `read_dir` sırasıyla dolaşır, mtime'a göre sıralama yoktur. Sınır kök dizin başınadır: tüm Claude projelerinin toplamı en fazla 50 dosyadır. `subagents/` ve `transcript_full.jsonl` dosyaları kotayı tükettikten **sonra** atlanır (833-846). Turu olmayan dosyalar da kotadan yer.
- Aynı desen başka yerlerde de var:
  - Gemini JSON: `take(30)` (928)
  - IDE çalışma alanları: `take(20)` (985)
  - Cursor istemleri: `take(16)` (1027)
- **Kanıt [REPRO R3]:**
  - 60 oturum ve 60 alt-ajan dosyasından yalnız **28** oturum içe aktarıldı.
  - En son yazılan 20 oturumun **12**'si eksik.
  - [REPRO R8/R9]: Gemini'de 40 dosyadan 30'u, Cursor'da 25 çalışma alanından 20'si alındı.
- **Etki:** Gerçek kurulumda alt-ajan dosyası boldur (bu makinedeki tek oturumda bile 11 alt-ajan `.jsonl` dosyası var [GERÇEK]). Bu yüzden içe aktarılan oturumlar keyfi bir alt kümedir ve en yeni oturumlar sık sık eksik kalır. Sınıra takılan dosyalar sessizce düşer, hiçbir yerde raporlanmaz.

### K3 [Y]: Liste `LIMIT 200` ve `updated_at` = içe aktarma zamanı. UI'de sayfalama yok

- **Konum:** `mirk-store/src/lib.rs:368-369`. `append_message` `updated_at = now` yazar (661). `create_thread_full` `created_at/updated_at = now` yazar. `app.js` `loadFoldersAndThreads` 200'ün ötesini istemez, "daha fazla" düğmesi yok.
- **Kanıt [REPRO R10]:** 231 thread oluşturuldu, `list_threads` **200** döndürdü. 2024-01-01 tarihli bir oturumun `updated_at` değeri içe aktarma anı (2026-12-07).
- **Etki:** Sıralama gerçek oturum yakınlığını değil içe aktarma sırasını yansıtır. Bu sıra da K2 yüzünden rastgeledir. 200'ü aşan geçmişte bazı oturumlar listede hiç görünmez. Arama da yalnız yüklü 200 thread içinde yapılır.

### K4 [Y]: Claude Code JSONL yanlış ayrıştırılıyor (meta mesajlar, parçalı asistan, sidechain, dallar)

- **Konum:** `session_importer.rs:475-560`.
- **Gerçek biçim [GERÇEK]:**
  - Satır türleri: `user` 59, `assistant` 73, `queue-operation` 44, `attachment` 35, `system` 19, `ai-title` 18, `last-prompt` 18, `api-request-route`, `atis-latch`, `tools-used`.
  - Asistan blokları: `tool_use` 29, `thinking` 25, `text` 19.
  - Kullanıcı satırları: dize içerikli 30, `tool_result` 29.
  - 17 kullanıcı satırında `isMeta: true` var.
  - Asistan API yanıtları satırlara bölünmüş: 41 `message.id`'nin 25'i birden çok satıra yayılıyor (en fazla 5 satır).
  - Her satırda `parentUuid`, `uuid`, `isSidechain`, `cwd` var.
- **Kusurlar ve kanıtları:**
  1. **`isMeta` filtrelenmiyor.** Sistem hatırlatmaları, "Stop hook feedback", başka oturumlardan gelen ajan mesajları ve görsel yer tutucuları kullanıcı mesajı olarak giriyor. [REPRO R1, gerçek dosya]: 34 kullanıcı turunun **20**'si bu tür meta içerik.
  2. **Asistan yanıtları `message.id` ile birleştirilmiyor.** Her satır ayrı balon oluyor ve yalnız `tool_use` içeren satırlar `"Tools run: X"` balonu üretiyor. [R1]: 50 asistan turunun **29**'u "Tools run:" balonu ve **27** ardışık asistan çifti var.
  3. **`isSidechain: true` satırlar ana sohbete karışıyor.** [REPRO R2] "SIDECHAIN subagent chatter" ana akışa girdi.
  4. **`<command-name>`, "Caveat:" ve `isCompactSummary` satırları kullanıcı turu sayılıyor.** Başlık da ilk kullanıcı turundan geliyor. [R2] Başlık `"Caveat: The messages below were generated by t"` oldu. Dosyadaki `ai-title`/`summary` satırları başlık için kullanılmıyor.
  5. **`parentUuid` ağacı yerine satır sırası kullanılıyor.** Mesaj düzenleme veya geri sarma ile oluşan terk edilmiş dallar düz listeye karışır. Ağaç alanlarının varlığı [GERÇEK] ile doğrulandı. Dallanma senaryosu bu ortamda gözlenmedi [DOĞRULANMADI].
  6. **`session_id` dosyadaki son `sessionId`'ye göre üzerine yazılıyor (480-483).** Aynı `sessionId`'yi taşıyan başka bir dosya (eski düzende kök dizindeki `agent-*.jsonl` ya da başka kopyalar) aynı dış kimliği alır. [REPRO R4] İki dosya da `parent-uuid` kimliğini aldı. Sunucu ikincisini sessizce atlar. Hangisinin kazanacağı `read_dir` sırasına bağlıdır, yani yanlış dosya ana oturum olarak görünebilir.
  7. **Klasör, *son* `cwd` değerinin son parçasından türetiliyor (485-491).** Oturum içinde dizin değişirse thread yanlış klasöre düşer.
  8. **Bozuk satırlar sayılmadan atlanıyor (476-478).** Örneğin yazım sırasında kesilmiş son satır [R2].

### K5 [Y]: Thread kimliği 20 karaktere kırpılıyor. Farklı oturumlar çakışıyor ve ikincisi sessizce kayboluyor

- **Konum:** `mirk-server/src/lib.rs:1913-1920`. `import_raw` geri dönüş yolu farklı uzunluk kullanıyor: `take(16)` (2038). Yani yeniden yüklemede UI'ye var olmayan bir `thread_id` dönüyor.
- **Kanıt [REPRO R5]:** Eski biçim Codex rollout dosyalarında (`session_meta` satırı yok) kimlik dosya köküdür. `rollout-2025-05-07T10-…` ve `rollout-2025-05-07T17-…` aynı `th-ext-rollout-2025-05-07T1` kimliğine düşüyor. Sonuç: aynı gün 10:00-19:59 arasındaki tüm eski Codex oturumlarından yalnız biri kalır.
- **ÇA notu:** `imp-` kimliğine 8 hex'lik içerik hash'i eklendi. Ama `imp-conversations--` önekiyle tid'e hash'in yalnız **1** karakteri giriyor. Bu yüzden `conversations*.json` yüklemeleri 16 kovaya çakışıyor. Düzeltme tid kırpması yüzünden fiilen etkisiz.

### K6 [Y]: Silinen veya bağlantısı kesilen geçmiş geri geliyor

- **Konum:** `scan_external_sessions_handler` varsayılan yolu (HEAD 1989; ÇA 2930) `history_source_allowed` kontrolünü yapmıyor. Açılış ve probe yolları yapıyor (367-380).
- **Silme tarafı:** `delete_thread` için kalıcı bir "silindi" kaydı yok.
- **Etki:**
  - Kullanıcı "Disconnect → geçmiş silinir" dedikten sonra **↻ Sync**'e basarsa o şirketin geçmişi geri gelir.
  - Tek tek silinen thread'ler bir sonraki açılış, probe veya Sync'te yeniden belirir.
  - Bunlar "yanlış oturumlar" algısını besliyor.

### K7 [Y]: Mirk'in kendi Codex ve Gemini çalıştırmaları ayrı yabancı oturum olarak geri içe aktarılıyor

- **Konum:** `providers.rs:2045` (`codex exec … <contextual_prompt>`), `2082/2128` (`gemini -p`). Kimlik bağlama (`link_thread_external_session`) yalnız Claude için yapılıyor (server 1727).
- **Etki:** CLI'nin kendi oturum kaydı bir sonraki taramada yeni thread olur. Bu thread'in başlığı ve ilk mesajı Mirk'in ürettiği bağlam istemidir ("Below are the previous conversation turns…").
- **Doğrulama durumu:** `codex exec`'in `~/.codex/sessions` altına rollout yazdığı ve `gemini -p`'nin `chats/` altına kayıt düştüğü [DOĞRULANMADI]. Ancak `codex exec resume` alt komutunun varlığı rollout'un kalıcı olduğunu gösteriyor.
- **Claude yolu:** Tur başarısız olup `bail` edilirse (2022-2026) oturum dosyası yine de oluşmuş olabilir ama bağlanmaz. Sonuç aynı: kopya thread.

### K8 [Y]: Cursor ve Antigravity IDE: yalnız kullanıcı istemleri geliyor, asistan yanıtları hiç gelmiyor

- **Konum:** `session_importer.rs:1015-1040`.
- **Kusurlar:**
  - SQL `key IN (…) LIMIT 1` sorgusu üç anahtardan keyfi birini seçiyor.
  - Yalnız `[{text}]` biçimli dizi işleniyor. `chatdata` nesne biçimi (`{tabs:[{bubbles}]}`) `as_array()` ile `None` dönüyor ve thread hiç oluşmuyor.
  - Tüm turlar `role: "user"` olarak yazılıyor ve en fazla 16 tane alınıyor.
  - Çalışma alanındaki tüm sohbetler tek thread'e birleşiyor.
  - Gerçek Composer sohbetleri (genelde `globalStorage/state.vscdb` → `cursorDiskKV` `composerData:*`/`bubbleId:*`) okunmuyor [DOĞRULANMADI: bu ortamda Cursor yok].
- **Kanıt [REPRO R9]:** Thread rolleri yalnız `["user"]`. `aiService.generations` anahtarı yok sayıldı.
- **HEAD ek kusuru:** `trim_start_matches("file:///")` POSIX'te baştaki `/` karakterini siliyor (R9: `home/u/my proj`). ÇA'da `file_uri_to_path` ile düzeltilmiş (`/home/u/my proj`).

### K9 [O]: Elle yükleme (`parse_raw_transcript_payload`) veri kaybediyor ve hatayı göstermiyor

- **Konum:** `session_importer.rs:1092-1203`. UI tarafı: `app.js` 2302-2316 (HEAD).
- **Kanıt [REPRO R6]:**
  - 3 sohbetlik JSON dizisinden **1** oturum çıkıyor (`a.first()`, 1121).
  - Çok satırlı (pretty-printed) tek JSON nesnesi reddediliyor (`!trimmed.contains('\n')`, 1118).
  - `content` blok dizisi olan mesajlar atlanıyor.
  - `system`/`tool` rolleri `assistant` oluyor (1133-1137).
  - HEAD'de `conversations-2026-11.json` ve `conversations-2026-12.json` aynı kimliği alıyor (`imp-conversations-`).
- **Sınır ve UI:** İçerik JSON gövdesinde gidiyor ve 2 MiB sınırına takılıyor (axum varsayılanı; ÇA'da `DEFAULT_BODY_LIMIT_BYTES`). Bu makinedeki 1 saatlik oturum zaten 1,38 MB. UI `if (res.ok)` dışındaki durumlarda (413/400) **hiçbir şey göstermiyor**. ZIP dosyası bu düğmeyle seçilirse `file.text()` ile bozuluyor.
- **Desteklenmeyen biçim:** ChatGPT dışa aktarması (`mapping` ağacı) desteklenmiyor. Yorum satırında "ChatGPT Web" yazıyor ama ayrıştırıcı yok.

### K10 [O]: Codex: `<user_instructions>` ilk mesaj ve başlık oluyor. Eski biçimde zaman damgası yok

- **Konum:** `session_importer.rs:689`. Yalnız `<environment_context>` filtreleniyor.
- **Kanıt [REPRO R5, yeni biçim]:** Başlık `"<user_instructions>\nAGENTS.md contents…"` oldu. Rollout satır biçimi kodun desteklediği zarfa göre kuruldu [DOĞRULANMADI: gerçek Codex dosyası yok].
- **Diğer:**
  - Eski biçimde `timestamp` yok. Mesaj tarihi içe aktarma anı oluyor (server 1955).
  - Aynı içerik hem `response_item` hem `event_msg` satırında geçiyor. Şu an `event_msg`'de rol olmadığı için yinelenme yok, bu doğru.

### K11 [O]: Gemini CLI: proje bilgisi kayıp, araç çağrıları düşüyor, 30 dosya sınırı

- **Konum:** `session_importer.rs:738-813, 919-933`.
- **Kusurlar:**
  - Klasör her zaman `"gemini-projeleri"` (Türkçe kalıntı) ve `working_dir` her zaman `None`. Tüm Gemini oturumları tek klasöre yığılıyor.
  - Boş `content` ile gelen `toolCalls` mesajları atlanıyor.
  - `logs.json` ve `checkpoint-*.json` dosyaları okunmuyor.
  - Gemini JSON dosyalarında boyut ve UTF-8 hataları sessizce `None` döndürüyor.
- **Kanıt [REPRO R8]:** 40 dosyadan 30'u alındı, klasör `gemini-projeleri`, `working_dir` `None`.

### K12 [O]: HEAD'de tek bir bozuk UTF-8 baytı tüm oturumu kaybettiriyor

- **Konum:** `session_importer.rs:442, 582, 739` (`read_to_string`).
- **Kanıt [REPRO R7]:** HEAD'de `is_err=true`. ÇA'da `read_transcript_lossy` ile düzeltilmiş (`is_err=false`, 128 MiB üst sınır).
- **ÇA'da hâlâ açık:** Bozuk satır ve atlanan dosya sayısı raporlanmıyor. 128 MiB'ı aşan bir transkript tamamen reddediliyor; en azından son kısmının okunması daha iyi olur.

### K13 [O]: İçe aktarma atomik değil. Hatalar yutuluyor ve yarım thread kalıcı oluyor

- **Konum:** server 1922-1957. Thread önce oluşturuluyor, mesajlar tek tek `let _ = append_message` ile ekleniyor.
- **Etki:** Süreç yarıda kesilirse (çökme, kilit hatası) thread yarım kalır. Sonraki taramalarda `existed` olduğu için hiç tamamlanmaz (K1).
- **HEAD ek riski:** `message_id = "m-" + 10 hex` (40 bit), `chat_messages.message_id` PRIMARY KEY. Büyük geçmişte çakışma olasılığı düşük ama sıfır değil ve sonuç sessiz kayıp. ÇA'da `new_id` tam UUID kullanıyor.
- **Engelleme:** `import_allowed_local_sessions` probe handler'ında async çalışma zamanını bloke ederek çalışıyor (785). Sync varsayılan yolunda `discover_default_local_agent_sessions` `spawn_blocking` içinde değil.

### K14 [D/O]: Klasör = basename. Aynı adlı farklı projeler birleşiyor

- **Konum:** `last_path_segment(cwd)`. `project_folders` `ON CONFLICT(folder_name)` ile ilk `working_dir` değerini koruyor (store 248).
- **Etki:** İki ayrı `…/app` projesinin oturumları tek klasörde görünür ve klasör ipucu yanlış yolu gösterir.
- **Yedek yol:** `decode_claude_project_slug` (`-home-u-my-app` → `app`) kayıplı ama yalnız `cwd` yoksa devreye giriyor.

### K15 [D]: Claude app export

- **Konum:** `claude_export.rs`.
- **Kusurlar:**
  - Yalnız `text` blokları alınıyor. Artifact ve `tool_use` içerikleri düşüyor [DOĞRULANMADI: gerçek export örneği yok].
  - 60 000 karakterde kırpma yapılıyor (18, 145-148).
  - HEAD'de tek bozuk sohbet (`sender: null` gibi) tüm export'u reddediyor (`#[serde(untagged)]`). ÇA'da tolere ediliyor ama atlanan sohbet sayısı kullanıcıya bildirilmiyor.
  - ÇA'da açılmış JSON için 128 MiB sınırı var. Çok büyük hesaplarda export tümden reddedilir.
  - Yeniden export edilen ve büyümüş sohbetler K1 yüzünden güncellenmez.

### K16 [D]: UI

- **Konum:** `app.js`.
- **Kusurlar:**
  - `openThread` için istek-yarış koruması yok: hızlı tıklamada geç gelen yanıt başka thread'i gösterebilir. Hatalar `catch (_) {}` ile yutuluyor.
  - Sync, yükleme ve probe hata durumlarında kullanıcıya mesaj yok.
  - Mesajlar sayfalanmıyor: tamamı tek `innerHTML` ile çiziliyor, çok uzun oturumlarda yavaş. Veri kaybı yok.
  - Mesaj zaman damgaları gösterilmiyor.

### Önceki rapordaki ipuçlarının durumu

| İpucu | Durum |
|---|---|
| `take(50)` sıralamasız düşürme | **Doğrulandı** (K2, R3). Ek bulgu: sınır filtrelemeden önce uygulanıyor. |
| `parse_raw_transcript_payload` yalnız ilk sohbeti alıyor | **Doğrulandı** (K9, R6) |
| `imp-{14}` kimlik çakışması | **HEAD'de doğrulandı.** ÇA'daki hash düzeltmesi tid kırpması yüzünden kısmen etkisiz (K5). |
| Bozuk satırların sayılmadan atlanması | **Doğrulandı** (K4.8), ÇA'da da açık |
| `read_to_string` UTF-8/boyut | **HEAD'de doğrulandı** (R7). ÇA'da düzeltildi. |
| Cursor `file:///` ayrıştırması POSIX'te `/` siliyor | **HEAD'de doğrulandı** (R9). ÇA'da düzeltildi. |
| ChatGPT desteği yok | **Doğrulandı** |
| Claude export ZIP | Destekleniyor (`claude_export.rs` + ayrı uç nokta). Ancak "Upload transcript" düğmesiyle ZIP verilirse sessizce başarısız oluyor. |
| `path_norm` `/c/` → `/mnt/c/` bozulması | **Geçmiş akışıyla ilgisiz.** `path_norm` yalnız executor, tunnel ve CLI'da kullanılıyor. ÇA'da `msys_heuristic_applies` ile düzeltilmiş görünüyor. |

---

## 3. Düzeltme tasarımı (dosya bazlı)

### 3.1 `crates/mirk-store/src/lib.rs` (efor: M)

**Yeni tablo `imported_sources`:**

```
(external_session_id PK, thread_id, source_agent, transcript_path,
 file_size, file_mtime, last_line_offset, last_message_key,
 imported_turns, tombstoned BOOL)
```

**Mesaj tekilleştirme:**

- `chat_messages` tablosuna `external_message_key TEXT NULL` sütunu ekle.
- `UNIQUE(thread_id, external_message_key)` kısıtı koy.
- Anahtar: Claude Code için `uuid`/`message.id`, Codex için satır hash'i, export için mesaj `uuid`'si.

**Yeni fonksiyonlar:**

- `upsert_imported_session(sess, turns) -> ImportOutcome{created, appended, skipped}`: tek bir IMMEDIATE transaction içinde çalışır. Thread'i oluşturur veya başlık, `resume_cmd` ve `working_dir`'i günceller. Yalnız yeni anahtarlı turları ekler.
- `thread.updated_at = max(turn.timestamp)`: içe aktarma anı yerine son tur zamanı kullanılır.
- `list_threads(limit, before_updated_at)`: imleçli sayfalama. Toplam sayı ayrıca döner.
- `tombstone_external_session(ext_id)`: `delete_thread` içe aktarılmış bir thread'i silerken çağırır.

### 3.2 `crates/mirk-server/src/lib.rs` (efor: M)

- `persist_imported_session` → `store.upsert_imported_session`.
- tid = `"th-ext-" + hex(sha256(source + ":" + external_session_id))[..24]`. Kırpılmış ham kimlik kullanılmaz. Eski tid'ler için geriye dönük eşleme `external_session_id` sütunu üzerinden yapılır.
- `import_raw` geri dönüş tid'i aynı fonksiyondan üretilir (16/20 tutarsızlığı kalkar).
- Sync varsayılan yolu: `history_source_allowed` filtresi eklenir. Tarama `spawn_blocking` içinde çalışır. Yanıta `scanned_files`, `skipped_files`, `bad_lines`, `truncated_by_limit`, `updated_threads` alanları eklenir.
- `probe_providers_handler` içindeki içe aktarma `spawn_blocking` içine alınır.
- Mirk'in kendi CLI turlarında Codex ve Gemini oturum kimliği de bağlanır. Codex için `codex exec --json` olay akışındaki `session_id`/`thread_id`; Gemini için karşılığı [DOĞRULANMADI]. Bağlanamıyorsa çalıştırma öncesi ve sonrası rollout dizini farkı alınıp yeni dosyaya tombstone konur.
- `import-raw` için gövde sınırı en az 64 MiB yapılır, ya da multipart/ham gövdeye geçilir.

### 3.3 `crates/mirk-bridge/src/session_importer.rs` (efor: L)

**Keşif:**

- `collect_*` fonksiyonları `(path, mtime, size)` toplar.
- Önce alt-ajan ve `transcript_full` dosyaları filtrelenir, sonra **mtime azalan** sıralanır, sonra yapılandırılabilir bir sınır uygulanır (varsayılan sınırsız veya ≥1000).
- Atlanan dosya sayısı `ScanReport`'ta döner.
- Değişmemiş dosyalar (`size` ve `mtime` aynı) yeniden ayrıştırılmaz: `imported_sources`'tan okunur.

**Claude Code ayrıştırıcısı (`parse_claude_code_jsonl_str`):**

- `isMeta`, `isSidechain`, `isCompactSummary`, `isVisibleInTranscriptOnly` satırları atlanır (ya da sıkıştırma özeti için ayrı rol kullanılır).
- `<command-name>`, `<local-command-stdout>`, `Caveat:` içerikli satırlar atlanır veya "komut" rozetiyle gösterilir.
- Yalnız `tool_result` içeren kullanıcı satırları atlanır.
- Ardışık asistan satırları **aynı `message.id`** ise tek tura birleştirilir: metinler birleşir, `tool_actions` toplanır. "Tools run:" balonu yalnız metinsiz birleşik turda kalır, o da isteğe bağlıdır.
- Sıra: son yaprak `uuid`'den `parentUuid` zinciri geri izlenerek aktif dal seçilir. Zincir kırıksa satır sırasına düşülür.
- Başlık önceliği: son `ai-title` → `summary` (aynı dosyadaki `leafUuid` eşleşmesi) → ilk gerçek kullanıcı istemi.
- Klasör: ilk `cwd` (oturumun başladığı dizin). Yoksa proje dizini adı.
- Dosya kökü UUID ise `session_id` dosya kökünden alınır. Satırlardaki farklı `sessionId` değerleri uyarı olarak raporlanır, sessizce üzerine yazılmaz.
- Her tura `external_message_key = uuid` atanır.
- `bad_lines` sayılır.

**Codex:**

- `<user_instructions>`, `<permissions instructions>`, `developer` rolündeki mesajlar ve `<environment_context>` filtrelenir.
- Eski biçimde ilk satırdaki `id` kullanılır, dosya kökü yerine.
- Eski biçimde zaman damgası yoksa oturum başlangıcı kullanılır, `now` değil.

**Gemini:**

- Proje `projectHash` üzerinden eşlenir. Mümkün değilse "Gemini CLI" adlı tek, İngilizce adlı bir klasör kullanılır [DOĞRULANMADI: hash → yol eşlemesinin kaynağı].
- `toolCalls` → `tool_actions`. Boş içerikli araç mesajları tek tura katlanır.

**IDE (`parse_ide_vscdb_readonly`):**

- Anahtarlar tek tek sorgulanır.
- `aiService.prompts` ve `aiService.generations` zaman sırasıyla eşleştirilir.
- `composer.composerData` ve globalStorage `cursorDiskKV` (`composerData:*`, `bubbleId:*`) okunarak sohbet başına thread üretilir [DOĞRULANMADI: şema sürüme göre değişiyor; gerçek dosyayla doğrulanmalı].
- `take(16)` kaldırılır.

**`parse_raw_transcript_payload`:**

- `Vec<ImportedAgentSession>` döndürür: dizideki tüm sohbetler.
- Pretty-printed tek nesne ve blok içerikler kabul edilir.
- Roller `system`/`tool` → atlanır veya ayrı tutulur.
- `chat_messages` görülünce `claude_export::parse_claude_export_json` yoluna yönlendirilir.
- ChatGPT için `mapping` ağacı ayrıştırıcısı eklenir (ayrı iş, efor M).

### 3.4 `crates/mirk-bridge/src/claude_export.rs` (efor: S)

- Mesaj düzeyinde tolerans: bozuk tek mesaj tüm sohbeti düşürmez.
- Atlanan sohbet ve mesaj sayıları yanıtta döner.
- `tool_use` girdilerindeki artifact metni isteğe bağlı eklenir.
- Kırpma için "tamamını göster" bilgisi tutulur (orijinal uzunluk).
- 128 MiB sınırı yeniden değerlendirilir: akışlı ayrıştırma veya daha yüksek sınır.

### 3.5 `apps/studio/public/app.js` (efor: S-M)

- Thread listesi imleçli sayfalanır (kaydırınca yükleme ya da "Daha fazla").
- Arama sunucu tarafında yapılır.
- Sync, yükleme ve probe hatalarında `showSdkBanner` ile hata gösterilir. Sync sonucunda "N yeni, M güncellendi, K atlandı" bildirilir.
- `openThread` için artan istek sayacı: eski yanıt yok sayılır.
- "Upload transcript" düğmesi `.zip` dosyasını claude-export uç noktasına yönlendirir.

### 3.6 Test planı

| Test | Yer | Kapsadığı kök neden |
|---|---|---|
| `scan_sorts_by_mtime_and_filters_before_limit`: 60 oturum + 60 alt-ajan; en yeni N'in hepsi gelmeli | session_importer | K2 |
| `claude_code_skips_meta_sidechain_and_merges_message_id`: §5 R2 fixture'ı; beklenen turlar `["Fix the login bug", "Looking at auth.rs (+Read)", "Fixed."]`, başlık `ai-title` veya ilk gerçek istem | session_importer | K4 |
| `claude_code_follows_parent_uuid_active_branch`: düzenlenmiş mesajla iki dal; yalnız son dal gelmeli | session_importer | K4.5 |
| `reimport_appends_only_new_turns_and_updates_updated_at` (R10 senaryosu): 2 → 4 tur, `updated_at` = son tur zamanı | mirk-store / server | K1, K3 |
| `tid_is_collision_free_for_long_common_prefixes`: R5 dosya adları ve `imp-conversations-*` | server | K5 |
| `sync_respects_disconnected_provider_and_tombstones` | server e2e | K6 |
| `list_threads_paginates_past_200` | mirk-store | K3 |
| `codex_filters_user_instructions` ve `codex_legacy_uses_first_line_id` | session_importer | K10, K5 |
| `raw_payload_imports_all_conversations_and_pretty_json` | session_importer | K9 |
| `cursor_imports_assistant_generations`: sentetik vscdb (R9) | session_importer | K8 |
| `import_is_atomic`: append hatasında thread oluşmamalı veya kaldığı yerden tamamlanmalı | server | K13 |
| Gerçek veri kontrolü: anonimleştirilmiş gerçek Claude Code/Codex/Gemini örnekleri `tests/fixtures/` altına; her biçim değişikliğinde güncellenir | tümü | biçim kayması |

### 3.7 Önceliklendirme ve efor

1. **K1+K3+K5+K13** (store upsert, kimlik hash'i, `updated_at`, atomiklik): ~2-3 gün. "Eksik mesaj", "eksik oturum" ve "sıralama" şikâyetlerinin çoğunu çözer.
2. **K2** (sıralama ve filtre-sonra-sınır): ~0,5 gün.
3. **K4** (Claude Code ayrıştırıcı): ~2 gün (dal izleme dahil).
4. **K6+K7** (tombstone, izin filtresi, kendi oturumlarını bağlama): ~1-1,5 gün.
5. **K8, K9, K10, K11, K15, K16**: toplam ~3-4 gün. ChatGPT ve Cursor composer ayrıştırıcıları ayrı değerlendirilmeli.

---

## 4. Repro'lar (adım adım)

| # | Senaryo | Beklenen | Gözlenen (HEAD) | ÇA |
|---|---|---|---|---|
| R1 | Gerçek Claude Code oturumu (316 satır) | yaklaşık 14 kullanıcı istemi + birleşik asistan yanıtları | 84 tur: 34 kullanıcı (20'si meta), 50 asistan (29'u "Tools run:"), 27 ardışık asistan çifti | aynı (85 tur) |
| R2 | Sentetik: summary, isMeta, `/clear`, thinking/text/tool_use aynı `message.id`, sidechain, compact summary, kesik satır | 3 tur, anlamlı başlık | 8 tur; başlık "Caveat: …"; sidechain içerikte | aynı |
| R3 | 60 oturum + 60 alt-ajan dosyası | 60 | 28; en yeni 20'nin 12'si eksik | aynı |
| R4 | İki dosya aynı `sessionId` | 1 doğru oturum | 2 oturum, aynı kimlik; hangisinin kaldığı `read_dir` sırasına bağlı | aynı |
| R5 | İki eski Codex rollout, aynı gün | 2 thread | ikisi de `th-ext-rollout-2025-05-07T1`; yeni biçimde başlık `<user_instructions>…` | aynı |
| R6 | Yükleme: 3 sohbetlik dizi / pretty JSON / benzer adlar / roller | 3 oturum / kabul / farklı kimlik / system atlanır | 1 / reddedildi / aynı kimlik / system ve tool asistan oldu, blok içerik düştü | kimlikler farklı ama tid'de 16 kova; diğerleri aynı |
| R7 | Bir satırda geçersiz UTF-8 | yalnız o karakter bozulur | tüm dosya hata, oturum yok | düzeltilmiş |
| R8 | 40 Gemini sohbeti | 40, proje klasörleri | 30, klasör `gemini-projeleri`, `working_dir` yok | aynı |
| R9 | 25 Cursor çalışma alanı, prompt + generation | 25, iki rol, `/home/u/my proj` | 20, yalnız `user`, `home/u/my proj` | 20, yalnız `user`, yol doğru |
| R10 | Büyüyen oturumu yeniden içe aktar; 231 thread | 4 mesaj, `updated_at` = 2024; 231 listelenir | 2 mesaj, `updated_at` = şimdi; 200 listelenir | aynı |

**Çalıştırma:** Harness repo dışında, `/tmp/claude-0/s/575087621664/scratchpad/` altında. Bu dizin geçicidir ve yeniden başlatmada silinebilir.

- Kaynak dosyalar:
  - `/tmp/claude-0/s/575087621664/scratchpad/harness/src/main.rs`
  - `/tmp/claude-0/s/575087621664/scratchpad/harness/Cargo.toml`
- Bağımlılık: HEAD'in `git archive` kopyası `/tmp/claude-0/s/575087621664/scratchpad/head`. ÇA varyantı `harness-wt` dizininde.
- R10, sunucunun `persist_imported_session` mantığını birebir kopyalayıp gerçek `MirkStore` üzerinde çalıştırır. Sunucu özel fonksiyon olduğundan doğrudan çağrılamadı.

```
S=/tmp/claude-0/s/575087621664/scratchpad
cd $S/harness && CARGO_TARGET_DIR=$S/harness-target cargo build --offline
$S/harness-target/debug/history-harness $S/repro [gerçek_claude_code.jsonl]
```

Manuel UI repro'su (K1):

1. Claude Code'da bir oturum aç ve iki mesaj yaz.
2. Mirk'te **↻ Sync**'e bas.
3. Aynı oturuma `claude --resume <id>` ile iki mesaj daha ekle.
4. Mirk'te tekrar **↻ Sync**'e bas: "✓ Up to date" yazar ve thread'de 2 mesaj kalır.

Manuel UI repro'su (K6):

1. Brain → Companies'den Claude'u devre dışı bırak (geçmiş silinir).
2. **↻ Sync**'e bas: Claude Code thread'leri geri gelir.
