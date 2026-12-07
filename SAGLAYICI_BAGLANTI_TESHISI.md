# Sağlayıcı Bağlantısı Teşhisi (Claude Code · Codex · Gemini CLI · Antigravity · Ollama)

Tarih: 2026-12-07 · Taban: `main` @ `84aa919` · Hakem incelemesi: kod değiştirilmedi.
Deneyler `/tmp/claude-0/s/575087621664/scratchpad` altında yapıldı. Kurulanlar: `@google/gemini-cli@0.72.0`, `@openai/codex@0.174.0`; makinede `claude 2.1.337` zaten vardı.

Kullanıcının şikâyeti: "Model bağlantısı, yapay zeka bağlantısı ve Gemini'deki modelleri çekmiyor; bağlantıları kusursuz yapman lazım; ve SDK kur diye sormana gerek yok, programın özelliği o."

---

## 0. Özet (12 satır)

1. **Windows'ta npm ile kurulan CLI'lar (Gemini, Codex) yanlış dosyaya çözülüyor.** `locate_sdk_binary` uzantısız POSIX shim dosyasını (`%APPDATA%\npm\gemini`) `.cmd` dosyasından önce buluyor (`providers.rs:447-456`). Bu dosya Windows'ta çalıştırılamıyor; sürüm okuma, giriş ve sohbet bu yüzden bozuluyor. Aynı hata `npm` için de geçerli.
2. **macOS/Linux'ta Gemini girişi hiç çalışmıyor.** `gemini` terminal (TTY) olmadan başlatılıyor (`providers.rs:1762`, `:1850-1859`). Bu ortamda denendi: CLI 41 koduyla hemen çıkıyor, UI ise "OAuth window opened" diyor.
3. **Gemini'de ikinci mesaj Windows'ta her zaman düşüyor.** İstem `--prompt=<metin>` argümanıyla gidiyor (`:2186`). Geçmiş eklendiğinde metinde satır sonu oluyor ve Rust, `.cmd` dosyalarına satır sonu içeren argümanı vermeyi reddediyor ("batch file arguments are invalid").
4. **API anahtarı yokken Gemini'nin model listesi 3 kalemlik, eski bir sabit liste** (`model_discovery.rs:1150-1156`, `:1250-1253`). Anahtar olsa bile canlı listenin çoğu "API only · soon" olarak gri kalıyor (`:1330`, `discovery.rs:93-95`, `app.js:924`).
5. **Önerilen çözüm (B):** Gemini CLI ≥0.67.0 `gemini models list -o json` komutunu sunuyor. Bu ortamda doğrulandı. Hesabın gerçekten seçebildiği listeyi CLI'ın kendi kimlik doğrulamasıyla veriyor; birincil kaynak bu olmalı. Anahtar varsa v1beta listesi eklenmeli. `cloudcode-pa` uçları belgesiz, liste için kullanılmamalı.
6. **Codex:** `codex login status` ile `codex debug models` doğrulandı. Mirk'in sabit yedek listesi (`gpt-5.4` …) güncel katalogla uyuşmuyor.
7. **Claude:** liste komutu yok. Takma adlar (`fable`, `opus`, `sonnet`, `haiku`), `settings.json` ve anahtar varsa `/v1/models` kullanılmalı. OAuth token ile model listelemek belgesiz, yapılmamalı.
8. **Kimlik doğrulama tespiti çoğunlukla dosya içeriğinde kelime aramasıyla yapılıyor.** Bu yüzden hem yanlış pozitif (Antigravity "klasör var = bağlı", Codex `len>20`) hem yanlış negatif (Gemini şifreli depo, `GEMINI_CLI_HOME`, `CLAUDE_CONFIG_DIR`) üretiyor. Ayrıca test bayrağı `MIRK_*_BIN` ayarlıyken tespit kodu hiç çalışmıyor, dolayısıyla testlerde doğrulanamıyor.
9. **Giriş sonrası tek bir 4 saniyelik kontrol var** (`app.js:1344-1350`); OAuth bitmeden durum sabitleniyor. Kurulumdan sonra girişe otomatik geçilmiyor. Ayrıca `npm` hatasının yalnızca ilk 3 stderr satırı gösteriliyor ve bunlar genelde `npm notice` / `npm warn` satırları.
10. **C kararı:** `window.confirm` ve `X-Mirk-Confirm` kaldırılabilir. Token, Host/Origin/Sec-Fetch korumaları gerçek sınırdır; onay başlığı scriptlere karşı koruma sağlamıyor. Kalması gerekenler: sabit paket listesi (zaten enum), yalnız Local modda çalışma, sağlayıcı başına kilit (409), görünür ilerleme ve bildirim, denetim kaydı.
11. **D planı:** 4 iş paketi, yaklaşık 6–8 geliştirici-günü. Testler sahte CLI betikleriyle yazılır (kurulu/değil, girişli/değil, npm yok, zaman aşımı, Windows shim).
12. **Kaynaklar:** gemini-cli `packages/core/src/config/models.ts`, `packages/cli/src/commands/models/list.ts`, Rust std `sys/args/windows.rs` (bağlantılar §B.6'da).

---

## A. Sağlayıcı başına uçtan uca akış ve başarısızlık nedenleri

### A.0 Ortak akış

| Adım | Kod |
|---|---|
| UI ilk yükleme: `GET /api/v1/providers` | `app.js:680` |
| Pasif yenileme: önbellekten tam probe + arka plan keşfi (en sık 20 sn'de bir) | `lib.rs:1047-1054`, `discovery.rs:204-217`, `:167-200` |
| Probe: 5 sağlayıcı **sırayla**; her biri ikili dosya arama + kimlik doğrulama + `--version` (4 sn zaman aşımı) | `providers.rs:1097-1367`, `:687-709` |
| "Verify": `POST /providers/probe` → zorunlu keşif (sağlayıcı başına 10 sn'de 1) + geçmiş içe aktarma | `lib.rs:1689-1712`, `model_discovery.rs:47` |
| Kurulum: shim `confirm()` → `X-Mirk-Confirm: yes` → `install_provider_sdk` | `lib.rs:1546-1556`, `:1785-1834`, `providers.rs:1388-1467` |
| Giriş: shim `confirm()` → `launch_provider_sdk_login` → başarılıysa `enabled=true` + içe aktarma | `lib.rs:1836-1877`, `providers.rs:1715-1860` |
| Aç/kapat: `PUT /toggle`; kapatınca o sağlayıcının **sohbet geçmişi Mirk'ten silinir** | `lib.rs:1744-1780`, `app.js:1238-1246` |
| Hazır olma koşulu: `enabled && installed && authenticated` | her blok, ör. `providers.rs:1177` |
| Router'a yalnız `runnable_via != Api` modeller girer | `discovery.rs:93-95`, `:270-278` |

### A.1 Claude Code

**Akış**
1. İkili dosya: `locate_sdk_binary(["claude"])`. PATH'e ek olarak `~/.local/bin`, `~/.claude/local`, masaüstü uygulamasının paketlediği CLI aranır (`providers.rs:405-461`, `:473-499`).
2. Kimlik doğrulama sırası (`:860-905`):
   - `~/.claude/.credentials.json` içinde metin araması,
   - `~/.claude.json` içinde `oauthAccount`,
   - `claude auth status` (JSON; 8 sn; yalnızca olumlu sonuç 60 sn önbellekte),
   - son çare: `~/.claude/projects` klasörü boş değilse "bağlı".
3. Kurulum: resmi yerel kurulum betiği (`curl … | bash` / `irm … | iex`, 600 sn). Başarısız olursa ve npm varsa `npm i -g @anthropic-ai/claude-code` (`:1388-1404`, `:1471-1537`).
4. Giriş: `claude auth login` (`:1726`).

**Başarısızlık nedenleri**
- **A1-1 Dosya kontrolleri CLI'dan önce geliyor** (`:861-881`). Süresi dolmuş veya iptal edilmiş token ya da `logout` sonrası kalan `oauthAccount` yanlış pozitif verebilir (logout'un bu alanı silip silmediği doğrulanmadı). `claude auth status` ise gerçek durumu söylüyor. Bu ortamda denendi: `{"loggedIn":true,"authMethod":"oauth_token",...}`, çıkış kodu 0. CLI varsa birincil kaynak o olmalı.
- **A1-2 `CLAUDE_CONFIG_DIR` dikkate alınmıyor**; sabit `~/.claude` kullanılıyor (`:861`, `:889`). Ortam değişkeniyle gelen `CLAUDE_CODE_OAUTH_TOKEN` ve `ANTHROPIC_API_KEY` yalnızca CLI yoluyla görülebiliyor.
- **A1-3 Olumsuz sonuç önbelleğe alınmıyor** (`:787-790`). Giriş yapılmamışken her `GET /providers` çağrısında `claude auth status` yeniden başlatılıyor (8 sn'ye kadar), üstüne 5 tane sıralı `--version` (her biri 4 sn'ye kadar). Probe 30 sn'ye kadar sürebilir.
- **A1-4 Giriş penceresi yalnız Windows'ta açılıyor.** macOS/Linux'ta `claude auth login` terminalsiz, stdout'u Mirk'e bağlı olarak başlatılıyor (`:1850-1859`). Tarayıcı açılmazsa URL kullanıcıya hiç ulaşmıyor; süreç arka planda takılı kalıyor ve kimse onu sonlandırmıyor. Tarayıcı açılırsa çalışabilir; masaüstünde doğrulanmadı.
- **A1-5 Kurulum betiği** sağlama toplamı doğrulanmadan çalıştırılıyor (SECURITY.md:53-55 bunu kabul ediyor). Hata durumunda yalnızca son 3 satır gösteriliyor (`:1520-1529`).
- **A1-6 Model kimlikleri:** takma adlar sabit `opus/sonnet/haiku` (`model_discovery.rs:817-825`). CLI 2.1.337 yardım metninde `'fable'` takma adı da geçiyor (bu ortamda `claude --help` ile görüldü); Mirk bunu bilmiyor.

### A.2 OpenAI Codex

**Akış**
1. İkili dosya: `codex` (`:1205`).
2. Kimlik doğrulama: `~/.codex/auth.json` (veya `$CODEX_HOME`) içinde `"tokens"`, `"access_token"` geçiyorsa **ya da dosya 20 bayttan uzunsa** bağlı sayılıyor (`:1044-1060`).
3. Kurulum: `npm i -g @openai/codex`.
4. Giriş: `codex login`.
5. Sohbet: `codex exec --skip-git-repo-check -m <id> -`, istem stdin'den (`:2139-2158`). Bu yol doğru.

**Başarısızlık nedenleri**
- **A2-1 Kimlik tespiti kaba.** `raw.len() > 20` neredeyse her JSON'u kabul eder; `"tokens": null` da eşleşir. Codex 0.174.0 `codex login status` sunuyor; bu ortamda girişsiz denendi: stdout `Not logged in`, çıkış 1. Birincil kaynak bu olmalı.
- **A2-2 Windows shim hatası** (bkz. A.6-1): npm `codex`, `codex.cmd`, `codex.ps1` üretir; Mirk uzantısız `codex` dosyasını seçiyor.
- **A2-3 Giriş macOS/Linux'ta terminalsiz.** `codex login` yerel bir geri dönüş sunucusu açıp tarayıcıyı başlatıyor; tarayıcı açılmazsa URL kayboluyor. Başsız ortamlar için `--device-auth` seçeneği var; Mirk bunu kullanmıyor.
- **A2-4 Model listesi** `~/.codex/models_cache.json`'a bağlı. Dosya yoksa eski sabit liste gösteriliyor (`model_discovery.rs:1142-1148`: `gpt-5.4`, `gpt-5.3-codex`, `codex-mini-latest`). Oysa 0.174.0 ile gelen katalog `gpt-6.2-sol`, `gpt-6.2-astra`, …, `gpt-5.5` içeriyor; `codex debug models` çıktısında görüldü (§B.3).

### A.3 Gemini CLI (şikâyetin merkezi)

**Akış**
1. İkili dosya: `gemini` (`:1259`).
2. Kimlik doğrulama: `~/.gemini/oauth_creds.json` içinde `refresh_token`/`access_token`, ya da `google_accounts.json` içinde `@` (`:1062-1082`).
3. Kurulum: `npm i -g @google/gemini-cli`.
4. Giriş: argümansız `gemini` (`:1762`).
5. Sohbet: `gemini --prompt=<bağlamlı istem> -m <id>` (`:2185-2192`).
6. Modeller: anahtar yoksa 3 kalemlik sabit liste (`model_discovery.rs:1150-1156`). Anahtar varsa `v1beta/models` (`:1266-1349`).

**Başarısızlık nedenleri**
- **A3-1 macOS/Linux girişi kesin bozuk.** Argümansız `gemini` TTY'siz başlatılıyor ve etkileşimsiz moda düşüyor. Bu ortamda denendi: `gemini </dev/null` → çıkış **41**, stderr: `Please set an Auth method in your …/.gemini/settings.json or specify one of the following environment variables before running: GEMINI_API_KEY, GOOGLE_GENAI_USE_VERTEXAI, GOOGLE_GENAI_USE_GCA`. Mirk ise `ok: true` ve "The Gemini CLI Google OAuth window opened" döndürüyor (`:1763-1768`).
- **A3-2 Windows'ta giriş yanlış dosyayı başlatıyor** (A.6-1). `cmd /C start "<başlık>" …\npm\gemini` uzantısız dosyayı açmaya çalışıyor; sonuç "bununla aç" iletişim kutusu ya da sessiz hata olur. Bu, kod okumasından çıkarıldı; Windows'ta çalıştırılarak doğrulanmadı.
- **A3-3 Windows'ta sohbet ikinci turda düşüyor.** `build_contextual_prompt` geçmiş varsa `\n` ekliyor (`:1871`, `:1876`). Rust std, `.cmd`/`.bat` hedefine satır sonu içeren argümanı `InvalidInput: "batch file arguments are invalid"` ile reddediyor (kaynak: rust-lang `library/std/src/sys/args/windows.rs`, `DISALLOWED: &[u8] = b"\r\n"`). Buna `cmd.exe`'nin 8191 karakterlik komut satırı sınırı da ekleniyor. Claude ve Codex bu sorunu yaşamıyor çünkü istemi stdin'den veriyorlar.
- **A3-4 Kimlik tespiti kör noktaları.** Gemini CLI kimliği şuralarda da tutabiliyor; Mirk bunların hiçbirini görmüyor:
  - `GEMINI_FORCE_ENCRYPTED_FILE_STORAGE=true` ile şifreli depo (`oauth_creds.json` yazılmaz),
  - `GOOGLE_APPLICATION_CREDENTIALS` (ADC),
  - `GEMINI_CLI_HOME` (kaynak: core `code_assist/oauth2.js:543-575`, `utils/paths.js:16-20`),
  - `GEMINI_API_KEY` (ortam değişkeni veya `~/.gemini/.env`),
  - `GOOGLE_GENAI_USE_VERTEXAI`.

  Ters yönde de sorun var: `oauth_creds.json` var ama `settings.json` içinde `security.auth.selectedType` yoksa etkileşimsiz çalıştırma 41 ile düşer, Mirk ise "bağlı" der (kaynak: `validateNonInterActiveAuth.ts`, bundle içinde görüldü).
- **A3-5 Anahtar kaynakları tutarsız.**
  - Mirk `GOOGLE_API_KEY`'i de Gemini anahtarı sayıyor (`model_discovery.rs:289`). Gemini CLI ise etkileşimsiz modda yalnızca `GEMINI_API_KEY`'i kabul ediyor (`getAuthTypeFromEnv`, bundle `chunk-CP2ZRJOD.js:335116-335133`).
  - `mirk-adapters/src/sdk.rs:292` yalnızca `GEMINI_API_KEY` okuyor ve bu dispatcher hiçbir yerden çağrılmıyor (ölü kod).
  - Mirk `~/.gemini/.env` dosyasını okumuyor.
  - Masaüstünden başlatılan Mirk süreci kabuk profilindeki `export`'ları görmüyor.
- **A3-6 Model listesi (şikâyetin kendisi).**
  - Anahtarsız: `GeminiDiscovery::offline_models` sabit listeyi döndürüyor (`model_discovery.rs:1250-1253`); UI "Built-in list, not fetched live" diyor (`app.js:949`). Liste de eski: CLI 0.72.0'ın varsayılanları `gemini-2.5-pro`, `gemini-3.5-flash`, `gemini-3.1-flash-lite`; önizleme erişimi olanlar için `gemini-3.1-pro-preview` ve `gemini-3-flash-preview`. Mirk'te `gemini-2.5-flash` var, 3.5 Flash ve Flash-Lite yok.
  - Anahtarlı: canlı modeller `RunnableVia::Api` olarak işaretleniyor (`:1330`). `merge_live_with_offline` yalnızca sabit listedeki 3 kimlikle eşleşenleri `Both` yapıyor (`:1487-1491`). Geri kalanı seçicide "API only · soon" olarak gri ve seçilemez (`app.js:1008-1010`, `:999`). Oysa CLI anahtarla her geçerli `-m` kimliğini çalıştırabilir: `resolveModel` bilinmeyen kimliği olduğu gibi geçirir (core `config/models.js` `default: resolved = normalizedModel`).
- **A3-7 Kullanım kotası** için `cloudcode-pa…/v1internal:retrieveUserQuota` zaten çağrılıyor (`usage.rs:323-398`). Bu uç belgesiz ve Mirk token'ı yenilemiyor (`:340-343`).

### A.4 Antigravity
- **A4-1 Kimlik doğrulama = "klasör veya ikili dosya var"** (`providers.rs:1033`). Hesapsız, oturumu kapalı ya da yalnızca uygulama kurulu olan durumlar da "Connected · Ready" görünüyor (yanlış pozitif).
- **A4-2 Sohbet aslında Antigravity'den geçmiyor;** yerel `claude` veya `gemini` CLI'ına yönlendiriliyor (`:2203-2256`). Model etiketleri de yanıltıcı: "Gemini 3.1 Pro (Low)" gerçekte `gemini-2.5-pro`, "Gemini 3 Flash" gerçekte `gemini-2.5-flash` (`model_discovery.rs:1172-1185`). Gemini CLI bozuksa (A3-1…3) Antigravity de bozuk demektir.
- **A4-3 Kurulum** yalnızca indirme sayfasını açıp `ok: true` döndürüyor (`providers.rs:1448-1456`). Kurulumu kimse doğrulamıyor.

### A.5 Ollama
- **A5-1** Kurulum indirme sayfasını açıyor ve `ok:true` döndürüyor (`:1457-1465`). Servis kapalıysa yalnızca `ollama serve` önerisi veriliyor; otomatik başlatma yok.
- **A5-2** "Giriş" düğmesi `ollama pull qwen2.5-coder:7b` başlatıyor. macOS/Linux'ta terminal açılmıyor; yaklaşık 4.7 GB'lık indirme ilerleme göstergesi olmadan arka planda sürüyor (`:1812-1824`, `:1855-1859`). Pencere başlığı Türkçe kalmış ("Ollama Model Indir").
- **A5-3** Tespit süreleri: bağlantı 400 ms, istek 1.5 sn (`:752-753`). Yavaş açılan bir servis "stopped" görünebilir; sonraki probe düzeltiyor.

### A.6 Platformlar arası ortak hatalar
- **A.6-1 (KRİTİK) Windows shim çözümü.** `locate_sdk_binary` her dizinde önce `dir/name` dosyasına (`is_file`) bakıyor, `.cmd/.exe/.bat` uzantılarını sonra deniyor (`providers.rs:445-458`). npm (cmd-shim) Windows'ta global bin dizinine `gemini` (sh betiği), `gemini.cmd` ve `gemini.ps1` yazar; Node kurulum dizininde de uzantısız `npm` betiği bulunur. Sonuç olarak:
  - uzantısız dosya seçiliyor ve `CreateProcess` ERROR_BAD_EXE_FORMAT verir,
  - `--version` boş kalıyor, `npm install` "Failed running npm install -g" ile düşüyor,
  - giriş ve sohbet "Could not run …" hatası veriyor.

  Claude Code bundan etkilenmiyor çünkü yerel kurulumu `claude.exe` üretiyor; Gemini ve Codex doğrudan etkileniyor. Bu, kod ve cmd-shim davranışından çıkarıldı; Windows'ta çalıştırılarak doğrulanmadı.
- **A.6-2 PATH bayat ve eksik.**
  - Mirk'in PATH'i süreç başladığında sabitleniyor; Node daha sonra kurulduysa `npm` bulunamıyor ve kullanıcı sonsuz "Node.js kur" döngüsüne giriyor (`:1405-1415`).
  - nvm, Volta, fnm, asdf, pnpm, bun global bin dizinleri ve özel `npm prefix -g` arama listesinde yok (`:433-437`).
  - macOS'ta GUI'den başlatılan uygulama kabuk PATH'ini görmüyor.
  - Kurulum başarılı olsa bile sonraki probe ikiliyi bulamayıp "Not installed" diyebilir.
- **A.6-3 `npm` hata mesajı kayboluyor.** Yalnızca stderr'in ilk 3 satırı gösteriliyor (`:1436-1445`). Bu satırlar genelde `npm warn deprecated …` ya da `npm notice …` oluyor. Bu ortamda görüldü: `npm warn deprecated @github/keytar@7.10.6` ve `npm notice New major version…`. Asıl `npm error code EACCES` gibi satırlar kesiliyor. Unix'te sistem Node'u ile `npm i -g` için genelde sudo gerekir; Mirk bunu ayırt etmiyor.
- **A.6-4 Eşzamanlılık.** Kurulum ve giriş için kilit yok. Çift tık ya da iki sekme iki `npm i -g` çalıştırır (Windows'ta EBUSY/ENOTEMPTY). Giriş tekrarlanınca birden fazla OAuth sunucusu açılır.
- **A.6-5 Hata mesajlarının kullanıcıya ulaşması.**
  - Kurulumda 2xx dışı yanıt (428, 499 iptal) genel "Installation failed. Please try again." metnine dönüşüyor (`app.js:1308-1310`); iptal de hata gibi görünüyor.
  - `probeAllSdksAndHistory` hata durumunda hiçbir şey göstermiyor (`app.js:1397-1416`) ve hiçbir sağlayıcı hazır değilken bile "All company SDKs and local sessions verified." diyor (`:1413`).
- **A.6-6 Yeniden bağlanma.**
  - Giriş isteği döndüğünde OAuth henüz bitmemiş oluyor. 4 sn sonra tek bir probe yapılıyor (`app.js:1344-1350`), ardından durum "Waiting for sign-in"de kalıyor.
  - Giriş "ok" dönünce `enabled=true` yazılıyor (`lib.rs:1862-1865`), oysa hesap henüz bağlı değil.
  - Kurulum bitince girişe otomatik geçilmiyor; kullanıcı ikinci kez tıklamak zorunda.
- **A.6-7 Bağlantıyı kesme.**
  - Kapatınca konular siliniyor (`lib.rs:1764-1767`): yıkıcı bir işlem ve "bağlantıyı kes" anlamıyla uyuşmuyor.
  - Süren sohbet turları iptal edilmiyor.
  - Arka planda kalan giriş süreçleri (macOS/Linux) sonlandırılmıyor.
  - CLI'ın kendi `logout` komutu çağrılmıyor; bu doğru bir tercih ama UI'da açıkça söylenmeli.
- **A.6-8 Test kör noktası.** `MIRK_{CLAUDE,CODEX,GEMINI}_BIN` ayarlıyken `authenticated=true` zorlanıyor (`providers.rs:1168-1171`, `:1222-1225`, `:1277-1280`). Bu yüzden kimlik doğrulama tespiti testlerde hiç çalışmıyor.
- **A.6-9 Hub modu.** Install ve login uçları hub modunda da açık; token sahibi uzak bir istemci sunucuya paket kurdurabiliyor. Bugün buna engel olan tek şey tarayıcıdaki `confirm()`.

---

## B. Gemini modelleri, API anahtarı olmadan

### B.1 Seçeneklerin değerlendirmesi

| Seçenek | Belgeli mi? | Doğrulama | Karar |
|---|---|---|---|
| (i) `GEMINI_API_KEY` ile `GET v1beta/models` | Evet (Gemini API `models.list`) | Mirk'te zaten var (`model_discovery.rs:1266`); mock testleri mevcut | **Ek kaynak**: anahtar varsa kullanılmalı; CLI anahtarla çalışıyorsa modeller `Both` sayılmalı |
| (ii-a) **`gemini models list -o json`** (CLI ≥0.67.0) | Evet: resmi CLI alt komutu, kaynağı `packages/cli/src/commands/models/list.ts` | **Doğrulandı** (aşağıda). Sürüm taraması: 0.66.0'da yok, 0.67.0 / 0.68.0 / 0.70.0 / 0.72.0'da var | **Birincil kaynak** |
| (ii-b) Kurulu paketteki model sabitlerini okumak | Hayır. Bundle içindeki chunk adları her sürümde değişen hash'ler (`chunk-CP2ZRJOD.js`) | Sabitler bulundu ama dosya yolu kararsız | **Reddedildi** (kırılgan); yalnızca ≤0.66 için Mirk'in sabit yedeği güncellenmeli |
| (iii) OAuth token ile `cloudcode-pa.googleapis.com/v1internal` (`loadCodeAssist`, `retrieveUserQuota` bucket'larındaki `modelId`) | **Hayır**, iç API | Liste ucu yok: `code_assist/server.js` içinde `listModels` yok; kota bucket'ları dolaylı bir liste veriyor | **Model listesi için reddedildi.** Gemini CLI'ın OAuth istemci kimliğini taklit etmek ve iç API'ye bağımlılık ToS ve kırılma riski taşıyor. Mevcut kota kullanımı `MIRK_USAGE_CHECKS=off` ile kapatılabilir durumda kalsın |
| (iv) `gemini -p … -m X` ile deneme yaparak doğrulama | Belgeli ama her deneme kota harcar | Kimliksiz denendi: çıkış 41 | **Reddedildi** (yavaş, maliyetli); yalnızca kullanıcı bir modeli seçtiğinde gerçek hata olarak gösterilsin |

### B.2 `gemini models list` deney sonucu (0.72.0, giriş yok, anahtar yok, boş HOME)

```
$ HOME=$PWD/ghome gemini models list -o json </dev/null   # çıkış 0, 1.3 sn
[ {"modelId":"auto","name":"Auto","description":"Let Gemini CLI decide ... gemini-2.5-pro, gemini-3.5-flash","contextLimits":{"inputTokens":1048576,"outputTokens":65536}},
  {"modelId":"gemini-2.5-pro", ...}, {"modelId":"gemini-3.5-flash", ...}, {"modelId":"gemini-3.1-flash-lite", ...} ]
```

- Kaynak koda göre (`handleList` / `buildAvailableModels`) kimlik doğrulama varsa önce `config.refreshAuth(authType)` çalışıyor; tarayıcı açılması `isBrowserLaunchSuppressed = () => true` ile bastırılıyor. Hesabın önizleme erişimi varsa listeye `gemini-3.1-pro-preview` (veya `gemini-3-pro-preview`) ve `gemini-3-flash-preview` ekleniyor.
- Kimlik doğrulama başarısız olursa CLI hata vermiyor, varsayılan kataloğa düşüyor (`debugLogger.debug("…falling back to default catalog")`).
- Yani bu komut, CLI'ın `/model` iletişim kutusunda gösterdiği hesap listesinin aynısını veriyor.
- Girişli hesapla önizleme modellerinin eklenmesi bu ortamda **doğrulanmadı** (OAuth yok); yalnızca kaynak koddan çıkarıldı.
- JSON alanları: `modelId`, `id`, `name`, `displayName`, `description`, isteğe bağlı `tier`, `contextLimits.{inputTokens,outputTokens}`.

### B.3 Claude Code ve Codex için aynı soru

- **Claude Code (anahtarsız, abonelik girişi)**
  - Liste komutu yok: 2.1.337 `--help` içinde `models` diye bir komut yok.
  - Doğru kaynaklar:
    - `--model` takma adları: yardım metni `'fable', 'opus', 'sonnet'` diyor; `haiku` Mirk'te zaten var,
    - `~/.claude/settings.json` içindeki `model` (veya `$CLAUDE_CONFIG_DIR`),
    - `ANTHROPIC_API_KEY` varsa belgeli `GET /v1/models` (zaten var).
  - OAuth token ile `/v1/models` çağırmak belgesiz; **yapılmamalı**.
  - Takma ad listesini yardım metninden ayrıştırmak bir seçenek, ama kırılgan olduğu için yalnızca **ek kaynak** olarak düşünülmeli. Aksi halde sabit takma adlar güncellenmeli (`fable` eklenmeli).
- **Codex (ChatGPT girişi)**
  - `codex debug models` hesaba göre yenilenmiş kataloğu JSON verir; `--bundled` ile yalnızca ikilideki katalog gelir. Bu ortamda girişsiz denendi: çıkış 0, `{"models":[{"slug":"gpt-6.2-sol","display_name":"GPT-6.2-Sol","visibility":"list","supported_reasoning_levels":[{effort,…}],…}, … {"slug":"codex-auto-review","visibility":"hide"}]}`.
  - Şema Mirk'in `parse_codex_models_cache` ayrıştırıcısıyla uyumlu (`slug`, `display_name`, `visibility:"hide"`).
  - Risk: komut `debug` ad alanında, yani kararlı bir sözleşme değil. Sıralama şöyle olmalı: `codex debug models` (10 sn zaman aşımı) → `models_cache.json` → `codex debug models --bundled` → sabit liste.
  - Kimlik için `codex login status` kullanılmalı (çıkış 0/1, doğrulandı).

### B.4 Gemini modelleri için karar (çalıştırılabilirlik dahil)

1. **`GeminiCliList` keşfi.** Gemini CLI kuruluysa ve sürümü ≥0.67 ise `gemini models list -o json` çalıştırılır.
   - Zaman aşımı 15 sn, stdin `null`, `cwd` = Mirk ana dizini (proje `.env` etkisini önlemek için).
   - Ortama `NO_BROWSER=true` eklenir (ek güvence; CLI zaten bastırıyor).
   - Windows'ta `.cmd` doğru çözülmeli (A.6-1).
   - Sonuç `ModelSource::CliCache` (veya yeni bir `CliList`) ve `RunnableVia::Cli` olarak işaretlenir.
   - Önbellek: TTL 15 dk; önbellek anahtarı = CLI sürümü + `settings.json`'un değiştirilme zamanı.
2. **Anahtar varsa** v1beta listesi canlı (`Live`) olarak alınır.
   - Ek olarak CLI'ın etkin kimlik tipi `gemini-api-key` ise (yani `GEMINI_API_KEY` ortamda veya `~/.gemini/.env` dosyasında, ya da `selectedType == "gemini-api-key"`), canlı modellerin hepsi `RunnableVia::Both` yapılır. CLI her `-m` kimliğini geçirebiliyor.
   - Kimlik tipi OAuth ise yalnızca CLI listesiyle kesişenler `Both` olur; kalanlar `Api` olarak kalır.
3. **CLI <0.67 ise** sabit yedek, 0.72.0 sabitleriyle güncellenir: `auto`, `gemini-2.5-pro`, `gemini-3.5-flash`, `gemini-3.1-flash-lite`, `gemini-3.1-pro-preview`, `gemini-3-flash-preview`. UI kullanıcıya "Update Gemini CLI for the live list" önerisini gösterir.
4. **Antigravity yedeği** de aynı kimliklerle yeniden etiketlenir: görünen ad ile `api_model_id` uyuşmalı.

### B.5 Kimlik doğrulama tespiti (Gemini)

- **Sıra:**
  1. Ortam değişkenleri ve `~/.gemini/.env`: `GEMINI_API_KEY`, `GOOGLE_GENAI_USE_VERTEXAI`, `GOOGLE_GENAI_USE_GCA`.
  2. `settings.json` içinde `security.auth.selectedType`.
  3. Kimlik dosyası: `oauth_creds.json` (`$GEMINI_CLI_HOME` dikkate alınarak), ya da şifreli depo bayrağı veya ADC.
- **"Bağlı" sayılma koşulu:** `selectedType` var **ve** ona uygun bir kimlik var. Yalnızca `oauth_creds.json` var ama `selectedType` yoksa durum "Needs one-time setup" olmalı; giriş akışı bu durumu düzeltir (B.6).
- **Ucuz doğrulama yöntemi:** `gemini models list` yanıtının içeriğinden kimlik başarısı anlaşılamıyor (CLI sessizce varsayılana düşüyor). Bu yüzden durum dosya ve ortam değişkenlerinden belirlenir. Gerçek doğrulama ilk sohbet hatasında yapılır; çıkış kodu 41 = `FATAL_AUTHENTICATION_ERROR` → "Waiting for sign-in".

### B.6 Gemini girişi: terminalsiz ve resmi yol (önerilen)

- **`gemini --acp`** (Agent Client Protocol; Zed gibi editörlerin kullandığı resmi stdio JSON-RPC). Adımlar: `initialize` → `authenticate {"methodId":"oauth-personal"}`.
  - ACP modunda CLI onay sormadan tarayıcıyı açar, yerel geri dönüşü bekler, ardından `security.auth.selectedType` değerini kendisi yazar (bundle `authenticate()`; `settings.setValue("User","security.auth.selectedType",method)`).
  - Bu ortamda `initialize` doğrulandı: `protocolVersion:1`, `authMethods:[oauth-personal, gemini-api-key, vertex-ai, gateway]`.
  - `authenticate` ekranı olmayan bu konteynerde tarayıcı bastırıldığı için kullanıcı kodu akışına düştü (stderr'de Google yetkilendirme URL'si + "Enter the authorization code"). Masaüstünde tarayıcıyla tamamlanması **doğrulanmadı**.
  - Ekranı olmayan sistemlerde ACP stdin kanalı kod girişiyle çakışır. Bu durumda URL kullanıcıya gösterilir ve terminal yoluna geçilir.
- **Yedek yol:** her işletim sisteminde gerçek bir terminal açılır.
  - Windows: mevcut yöntem, `.cmd` düzeltmesiyle.
  - macOS: `osascript -e 'tell application "Terminal" to do script …'` ya da geçici bir `.command` dosyası + `open`.
  - Linux: sırayla `x-terminal-emulator`, `gnome-terminal`, `konsole`, `xterm`.

**Kaynak bağlantıları:**
- https://github.com/google-gemini/gemini-cli/blob/main/packages/core/src/config/models.ts (raw okundu; `VALID_GEMINI_MODELS` npm 0.72.0 ile birebir aynı)
- https://github.com/google-gemini/gemini-cli/blob/main/packages/cli/src/commands/models/list.ts (raw okundu)
- `packages/cli/src/validateNonInterActiveAuth.ts`, `packages/core/src/code_assist/oauth2.ts`, `packages/core/src/code_assist/server.ts` (npm paketinin içinde okundu)
- https://github.com/rust-lang/rust/blob/master/library/std/src/sys/args/windows.rs (`make_bat_command_line`, `\r\n` yasağı)
- Gemini API models.list: https://ai.google.dev/api/models#method:-models.list (belgeli uç; bu incelemede canlı çağrılmadı)

---

## C. Onay penceresi (`confirm()` + `X-Mirk-Confirm`) kaldırılırsa

**Bugün neyi koruyor?**
- Tarayıcıdan gelen saldırılara (CSRF, DNS rebinding) karşı asıl korumalar şunlar:
  - Host loopback kontrolü,
  - Origin = Host eşleşmesi,
  - `Sec-Fetch-Site: cross-site` reddi (`lib.rs:1200-1226`, `:1308-1341`),
  - zorunlu token (`:1355-1369`).
- `X-Mirk-Confirm` başlığını token sahibi herhangi bir script kendisi ekleyebilir (`lib.rs:1785-1791`). Dolayısıyla güvenlik sınırı değil; yalnızca "yanlışlıkla tıklama" engeli. Token'ı ele geçiren bir yerel süreç zaten sohbet turlarıyla CLI'ları çalıştırabiliyor.
- Kurulacak paket adı kullanıcı girdisinden gelmiyor: `ProviderId` enum'undan sabit bir eşleme (`providers.rs:1398-1403`). Komut enjeksiyonu yüzeyi yok.

**Kaldırmanın etkisi:** düşük. Tek tık artık doğrudan bir süreç başlatıyor; bu, kullanıcının istediği davranış. Asıl risk tarayıcı dışındaki istemciler, yani hub modu.

**Kaldırılırsa kalması veya eklenmesi gereken korumalar (öneri):**
1. **Yalnız Local mod.** Hub modunda `/install` ve `/login` 403 döner ("Installing provider tools is only available in the local app."). İsteğe bağlı bir `--allow-remote-provider-setup` bayrağı eklenebilir.
2. **Sabit allowlist.** Paket adları ve kurulum URL'leri derleme zamanında sabit kalır (bugünkü gibi). `npm` çağrısı şu biçimde olur: `install -g --no-fund --no-audit <pkg>@latest`. Sürüm sabitlenmez; resmi `latest` kullanılır.
3. **Sağlayıcı başına tek uçuş.** Bir `Mutex` ile, devam eden kurulum veya giriş varsa 409 döner ("Already installing…"). Dakikada en fazla 3 deneme.
4. **Görünür ilerleme ve bilgilendirme toast'ı.** Kurulum başlar başlamaz kartta spinner ve "Installing Gemini CLI from npm (official package @google/gemini-cli)…" metni gösterilir. Bittiğinde sonuç toast'ı çıkar. Kurulum arka plan iş olarak yürür ve durum ucuyla izlenir (§D, WP3).
5. **Denetim kaydı.** `info!` ile sağlayıcı, işlem, istemci kaynağı (`ClientOrigin`) ve sonuç loglanır. Store'a son 20 işlem yazılır. SECURITY.md güncellenir ("one click installs the official package without a dialog").
6. **Tetikleyici olarak açık kullanıcı eylemi şartı.** Arka planda sessiz otomatik kurulum yapılmaz. "SDK kur diye sorma" isteği şöyle karşılanır: **tek bir "Connect" düğmesi** kurulum → giriş → doğrulama zincirini onay sormadan yürütür. İlk açılışta, hiç tıklanmadan global npm paketi kurmak önerilmez (beklenmedik sistem değişikliği; Node yoksa yarım kalır).
7. `confirm()` yalnızca yıkıcı kalan tek işlemde, yani geçmiş silen "kapat"ta kalabilir. Daha iyisi: kapatma geçmişi silmez, yalnızca gizler (§D).

**Net öneri:** `STUDIO_AUTH_SHIM` içindeki install/login `confirm()` bloğu (`lib.rs:1546-1556`) ve `consent_given`/`consent_required` (`:1785-1798`) kaldırılsın. Yerine 1–5 numaralı korumalar eklensin. `e2e_security.rs:864-870` testi şu şekilde güncellensin: "Local: 202/200; Hub: 403; eşzamanlı ikinci istek: 409".

---

## D. Somut uygulama planı

### WP1: İkili dosya çözümü ve süreç başlatma (kritik, yaklaşık 1.5 gün)
**`crates/mirk-bridge/src/providers.rs`**
- `locate_sdk_binary`: Windows'ta yalnızca `PATHEXT` uzantıları (`.exe`, `.cmd`, `.bat`, `.com`) kabul edilsin; uzantısız dosya hiç seçilmesin. Unix'te çalıştırma izni (`mode & 0o111`) kontrol edilsin.
- Arama dizinlerine eklenecekler:
  - `npm prefix -g` sonucu (bir kez hesaplanıp önbelleğe alınır; Windows'ta `<prefix>`, Unix'te `<prefix>/bin`),
  - `~/.volta/bin`, `~/.nvm/versions/node/*/bin` (en yeni sürüm), `~/.local/share/fnm/aliases/default/bin`, `~/.asdf/shims`, `~/Library/pnpm`, `~/.bun/bin`.
- macOS/Linux: başlangıçta bir kez `$SHELL -lic 'printf %s "$PATH"'` (3 sn zaman aşımı) çalıştırılıp giriş kabuğunun PATH'i yakalansın.
- Windows: Node kurulduktan sonra PATH'in kayıt defterinden (`HKCU\Environment`, `HKLM\…\Session Manager\Environment`) yeniden okunması.
- Gemini sohbeti: istem stdin'den gönderilsin, argüman olarak yalnızca `--prompt= ` (boşluk) ve `-m <id>` kalsın. CLI stdin'i istemin önüne ekliyor (bundle'da `stdinData` birleştirmesi görüldü). Çok satırlı istemin uçtan uca davranışı girişli bir hesapla **doğrulanmalı**.
- `spawn_interactive_login_terminal`: macOS ve Linux için gerçek terminal açılsın (§B.6 yedek yol). Terminal bulunamazsa `ok:false` dönsün ve elle çalıştırılacak komut gösterilsin.
- `npm` hata özeti: `npm error` / `ERR!` içeren satırlar önceliklidir. `EACCES` görülürse şu metin gösterilsin: "npm needs permission to install global packages. Fix npm's global folder (npm config set prefix ~/.npm-global) or use a Node version manager, then retry."

**Testler (Unix, sahte betiklerle; Windows için `#[cfg(windows)]`):**
- Uzantısız + `.cmd` içeren geçici dizinde Windows'ta `.cmd` seçilir; Unix'te çalıştırma izni olmayan dosya seçilmez.
- `npm` yok → kurulum sonucu "Node.js required".
- Sahte `npm` stderr'e `npm warn…` ×3 ve ardından `npm error code EACCES` yazar → mesajda EACCES görünür.
- Sahte `npm` 700 sn uyur → zaman aşımı mesajı (test için zaman aşımı enjekte edilebilir olmalı, ör. `install_timeout` parametresi).
- Gemini sahte CLI istemi stdin'den alır → çok satırlı istem tek parça ulaşır.

### WP2: Kimlik doğrulama tespiti ve model keşfi (yaklaşık 2 gün)
**`providers.rs`**
- `check_claude_auth`: CLI varsa birincil kaynak `claude auth status` olsun (olumsuz sonuçlar 15 sn önbellekte); dosyalar yedek; `CLAUDE_CONFIG_DIR` dikkate alınsın.
- `check_codex_auth`: `codex login status` (çıkış kodu) birincil; `auth.json` gerçek JSON olarak ayrıştırılsın (`tokens.access_token` veya `OPENAI_API_KEY` alanı dolu mu).
- `check_gemini_auth`: §B.5 sırası uygulanır; `$GEMINI_CLI_HOME` ve `~/.gemini/.env` okunur (yalnızca anahtarların varlığına bakılır, değerleri loglanmaz).
- Antigravity: `authenticated` yalnızca `antigravity_signed_in_email` bulunursa veya kullanılabilir bir Gemini/Claude CLI hazırsa true olsun. Aksi halde "Open Antigravity and sign in".
- `MIRK_*_BIN` için zorla `authenticated=true` kaldırılsın; testler sahte HOME + sahte CLI ile gerçek tespit kodunu çalıştırsın.
- Probe paralelleştirilsin: 5 sağlayıcı `join!` ile; `--version` çağrıları `spawn_blocking` içinde eşzamanlı. Hedef: <3 sn.

**`model_discovery.rs`**
- `GeminiCliList` (§B.4); `gemini_fallback_models` güncellensin.
- Gemini kimlik tipi anahtar ise canlı modeller `Both` (`merge_live_with_offline` sağlayıcıya özel davranış alır).
- `CodexCli`: `codex debug models` → önbellek → `--bundled` → sabit liste; sabit liste güncellensin.
- Claude takma adlarına `fable` eklensin.
- `credentials_from_env`: `GOOGLE_API_KEY` yalnızca listeleme için kullanılsın, CLI'ın çalıştırabilirliğini belirlemesin (A3-5).

**Testler:**
- Sahte `gemini` betiği `models list -o json` için sabit JSON basar → keşif sonucu `CliCache`, model sayısı 6, `runnable_via=cli`.
- Sahte CLI 41 ile çıkar → sabit yedeğe düşülür, hata türü gösterilir.
- Sahte CLI 20 sn uyur → 15 sn bütçe aşılır → yedek liste.
- Sahte `codex`: `login status` 0/1, `debug models` JSON.
- Sahte `claude`: `auth status` `loggedIn:false` → "Waiting for sign-in".
- Gemini: `settings.json` yok + `oauth_creds.json` var → "Needs one-time setup".
- Ortamda `GEMINI_API_KEY` + mock v1beta → tüm modeller `Both`.

### WP3: Sunucu uçları ve onaysız tek tık akışı (yaklaşık 1.5 gün)
**`crates/mirk-server/src/lib.rs`**
- Shim'deki install/login onayı ve `consent_*` kaldırılır. Hub modunda 403.
- Sağlayıcı başına `tokio::sync::Mutex` + çalışan iş kaydı tutulur.
- `POST /providers/:id/connect`: iş başlatır ve hemen döner (`202 {job_id}`). Arka planda kurulum gerekirse kurulum, ardından giriş (gerekirse), ardından giriş bitene kadar her 3 sn'de bir yalnızca o sağlayıcı için kimlik kontrolü yapılır (en fazla 5 dk).
- `GET /providers/:id/job`: `{phase: installing|signing_in|verifying|done|failed, message}` döner. Eski `/install` ve `/login` uçları bu işin ince sarmalayıcıları olarak kalır.
- Giriş başarısı `enabled=true` yazmak için **yetmez**. `enabled=true` ancak gerçekten `authenticated` olunca yazılır.
- Toggle kapalı: geçmiş silinmez; `hidden_by_provider` bayrağıyla gizlenir. Silme ayrı bir "Remove imported history" eylemi olur.

**`discovery.rs`:** giriş tamamlandığında o sağlayıcı için zorunlu keşif çalışır; 10 sn hız sınırı sistem kaynaklı çağrılara uygulanmaz.

**Testler (`e2e_security.rs`, yeni `e2e_provider_connect.rs`):**
- Local modda header olmadan kurulum çalışır.
- Hub modunda 403.
- Eşzamanlı ikinci istek 409.
- Sahte CLI + sahte HOME ile iş fazları sırayla ilerler; giriş "tamamlandığında" (test kimlik dosyasını yazar) iş `done` olur ve sağlayıcı `ready` olur.

### WP4: Studio arayüzü (yaklaşık 1–1.5 gün)
**`apps/studio/public/app.js`**
- Kartlardaki kontrol düğmeleri tek bir düğmeye iner: **Connect** (kurulu değil / girişsiz), **Reconnect** ve aç/kapat (bağlı).
- İş fazları için iş durumu ucu (`job`) düzenli olarak sorgulanır; iş bitince model listesi yenilenir.
- Hata metni her zaman sunucunun `message` alanından gelir. 4xx/5xx durumlarında `error` gösterilir.
- "Verify" sonucu gerçek duruma göre yazılır (aşağıdaki metinler).
- Model seçicide Gemini için CLI liste kaynağı rozeti: "From Gemini CLI".

**Kullanıcıya gösterilecek metinler (İngilizce UI):**

| Durum | Metin |
|---|---|
| Kurulum başladı | `Installing Gemini CLI (official npm package @google/gemini-cli)…` |
| Claude kurulumu | `Installing Claude Code with Anthropic's official installer…` |
| Node yok | `Gemini CLI needs Node.js 20 or newer. We opened nodejs.org — install it, then press Connect again.` |
| npm izin hatası | `npm can't write to its global folder (permission denied). Set a user folder with "npm config set prefix ~/.npm-global" or use a Node version manager, then retry.` |
| Kurulum zaman aşımı | `The installer didn't finish within 10 minutes. Check your internet connection and press Connect to retry.` |
| Kuruldu ama bulunamadı | `Installed, but Mirk can't find the "gemini" command yet. Restart Mirk so it picks up the new PATH.` |
| Giriş başladı (tarayıcı) | `Finish signing in to Google in your browser. This card updates automatically.` |
| Giriş başladı (terminal) | `A terminal window opened for Google sign-in. Complete it there; this card updates automatically.` |
| Terminal açılamadı | `Couldn't open a terminal. Run "gemini" in your own terminal once to sign in, then press Verify.` |
| Giriş bekleniyor (zaman aşımı) | `Still waiting for sign-in. Press Verify after you finish, or Connect to start over.` |
| Bağlandı | `Gemini connected (you@example.com) · 6 models from Gemini CLI.` |
| Tek seferlik kurulum eksik | `Gemini is signed in but not set up for background use. Press Connect to finish setup.` |
| Kimlik hatası (çıkış 41) | `Gemini rejected the sign-in. Press Reconnect to sign in again.` |
| Eski CLI | `Update Gemini CLI to 0.67 or newer to load your account's model list (showing a built-in list).` |
| Zaten çalışıyor | `Already connecting Gemini…` |
| Hub modu | `Installing provider tools is only available in the local Mirk app.` |
| Verify (hepsi tamam) | `3 of 5 providers connected. Gemini: waiting for sign-in. Ollama: service not running.` |
| Kapatma | `Gemini disconnected. Its chats are hidden, not deleted; reconnect to show them again.` |
| Ollama servis kapalı | `Ollama is installed but not running. Start the Ollama app, then press Verify.` |
| Antigravity girişsiz | `Antigravity is installed but not signed in. Open Antigravity and sign in with Google.` |

### Efor ve sıralama
| Paket | Efor | Bağımlılık |
|---|---|---|
| WP1 (ikili dosya/PATH/stdin/terminal) | 1.5 gün | — (önce bu; Windows Gemini/Codex'i açar) |
| WP2 (kimlik + keşif) | 2 gün | WP1 |
| WP3 (uçlar + iş akışı + onaysız) | 1.5 gün | WP1 |
| WP4 (UI + metinler) | 1–1.5 gün | WP3 |
| Windows elle doğrulama (npm Node, nvm-windows, boşluklu kullanıcı adı) | 0.5 gün | hepsi |
| **Toplam** | **yaklaşık 6.5–7 gün** | |

### Riskler
- **ACP girişi** masaüstünde doğrulanmadı. Yedek yol (terminal) mutlaka bulunmalı. ACP protokol sürümü değişebilir; `protocolVersion` kontrol edilmeli.
- **`codex debug models`** kararlı bir sözleşme değil. Ayrıştırma savunmacı olmalı ve yedek zinciri korunmalı.
- **`gemini models list`** yalnızca ≥0.67'de var. Daha eski kurulumlarda sabit liste gösterilir ve güncelleme önerilir.
- **Giriş kabuğu PATH yakalama** kullanıcının `.zshrc` dosyasını çalıştırır: yan etki ve yavaşlık riski var. Zaman aşımı ve `-i` olmadan deneme gerekir.
- **Windows kayıt defterinden PATH okuma** için yeni bir bağımlılık (`winreg`) gerekebilir.
- **Geçmişin silinmek yerine gizlenmesi** store şemasında küçük bir migrasyon gerektirir.
- **Mevcut kota kodu** (`usage.rs`) belgesiz uç kullanıyor; model listesine genişletilmemeli.
