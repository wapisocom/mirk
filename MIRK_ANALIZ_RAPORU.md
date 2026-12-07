# Mirk: Hakem Raporu (Birleştirilmiş ve Doğrulanmış Analiz)

> Kapsam: `/home/user/mirk` (v0.3.1, commit `e39ee6c`): `mirk-core`, `mirk-store`, `mirk-adapters`, `mirk-bridge`, `mirk-server`, `mirk-cli`, `apps/studio`, CI, kurulum betikleri, README/SECURITY/docs.
> Girdi: dört bağımsız analist raporu (a1 core/store, a2 adapters/bridge, a3 server/cli, a4 UI/CI/hijyen).
> Yöntem: Kritik ve yüksek önemli her bulgu kaynak kod okunarak yeniden doğrulandı. Şüpheli olanlar, projeye path bağımlılığı olan ayrı bir deney crate'iyle (scratchpad, proje dışında) çalıştırılarak sınandı. `cargo test --workspace --offline` çalıştırıldı ve **48 testin tamamı geçti**. Proje kaynak dosyalarının hiçbiri değiştirilmedi.
> Tarih: 2026-12-07

---

## 1. Yürütme Özeti

Mirk iyi organize edilmiş, `unsafe` içermeyen, clippy'den temiz geçen ve testleri yeşil olan bir Rust çalışma alanı. Arayüz tarafında XSS hijyeni de iyi. Buna karşın **projenin kendisini anlatırken öne çıkardığı iki şey kodda yok**: deterministik "≥95/100 Hakem kapısı" ve "imzalı insan onayı". Hakem üretimde sabit `true` girdilerle çalışıyor. Onay ve doğrulama olaylarının tamamı istemciden ham `SessionEvent` olarak kabul ediliyor. Bunlara ek olarak:

- **Hub modu ve `/ws/agent` tüneli tamamen kimlik doğrulamasız.** Hub'a ulaşabilen herkes, bağlı her iş istasyonunda `sh -c` ile komut çalıştırabilir. Bu, uzaktan kod yürütme (RCE) demek.
- README ve spesifikasyonda geçen birçok bileşen **ölü kod ya da taslak (stub)** durumunda: SDK dağıtıcısı, Faz 4 orkestratörü, Devsly MCP istemcisi, OAuth akışı, Beta-Binomial çevrimiçi öğrenme, PostgreSQL ve Tauri paketleme.
- **CI hiç test çalıştırmıyor.** Sürümler test kapısı, checksum ya da imza olmadan yayınlanıyor. Kurulum betikleri `main` dalının ucunu `--locked` kullanmadan derliyor.
- Spesifikasyondaki **"Composite System Score 97.6/100" kendi kendine verilmiş bir puan** ve hiçbir ölçüme dayanmıyor.

**Hakem olgunluk puanı: 44/100** (gerekçesi §7'de). Projenin iddia ettiği 97.6/100 ile arada yaklaşık 54 puan fark var.

### Karar istatistikleri (birleştirme sonrası 40 ana bulgu: H-01…H-36 ve 4 ret)

| Karar | Adet |
|---|---|
| DOĞRULANDI | 25 |
| KISMEN (gerçek ama kapsamı veya önemi abartılmış ya da hatalı) | 11 |
| REDDEDİLDİ (yanlış alarm ya da yalnızca ölü konfigürasyonu etkiliyor) | 4 |

Nihai önem dağılımı: Kritik 2, Yüksek 6, Orta 18, Düşük 10. Ayrıca 14 vaat/gerçek maddesi var (§5).

Önem derecesi değiştirilenler: 8 bulgu düşürüldü, 1 bulgu yükseltildi (bkz. §4).

### İlk 5 öncelikli bulgu

1. **H-01 [KRİTİK]** Hub modu, `/ws/agent` ve bridge tüneli kimlik doğrulamasız. Sonuç: uzaktan komut yürütme ve agent sahteciliği.
2. **H-02 [KRİTİK]** Hakem ve insan onayı kapısı, istemcinin gönderdiği ham `SessionEvent` (WS `ApplyEvent` ve REST `/events`) ile tek mesajda atlanabiliyor. Sahte `JobCompleted` ile de aynı sonuç alınıyor.
3. **H-03 [YÜKSEK]** Üretimdeki Hakem değerlendirmesi ve `mirk audit` sabit `true` girdilerle çalışıyor. Puan fiilen yalnızca çıkış koduna bağlı.
4. **H-04 [YÜKSEK]** CI'da test, clippy, fmt, audit ve PR tetikleyicisi yok. Sürüm test kapısız, imzasız ve checksum'sız yayınlanıyor.
5. **H-05 [YÜKSEK]** Kurulum zinciri: `curl|bash` ve `irm|iex` değiştirilebilir `main` dalına bağlı, `cargo install --git` sabitlemesiz (`--locked` ve tag yok), rustup `-y` ile onaysız kuruluyor.

---

## 2. Analist Raporlarının Güvenilirliği

| Analist | Genel isabet | Tespit edilen hatalar |
|---|---|---|
| a1 (core/store) | Yüksek. Deneyle doğrulanan bulgular gerçekten doğru. | K1 (NaN) "Kritik" olarak abartılmış: NaN JSON ile taşınamıyor. `protocol.rs:392` atfı yanlış (dosya 144 satır, doğrusu `:26`). mirk-core'da "9 test" deniyor, gerçekte 12. Y3 ve Y5'in önemi sunucu yolundaki hafifletmeler hesaba katılmadan verilmiş. |
| a2 (adapters/bridge) | İçerik isabetli ama satır numaraları güvenilmez. | `executor.rs:275-411` atıfları geçersiz: dosya 254 satır (doğru aralıklar 94-161, 165-191, 216-254). K-2 (OAuth) "Kritik" olarak abartılmış: akış hiç tamamlanmadığı için sızan bir token yok. Y-2'deki "tünel yolunda hijyen kontrolü yok" iddiası eksik: sunucu, gönderim (dispatch) anında kontrol ediyor (`lib.rs:312`). "Claude yolu stdin ile çözülmüş" iddiası yalnızca `providers.rs` için geçerli; bridge yürütücüsü Claude'a da istemi argv ile veriyor. |
| a3 (server/cli) | Yüksek. Build, test ve clippy gerçekten çalıştırılmış. | Bazı satırlar yaklaşık (`~`). F8'deki panic etkisi abartılmış: hyper paniği bağlantı başına izole ediyor. |
| a4 (UI/CI) | CI, kurulum ve a11y bulguları doğru. | CSP bulguları (2.1, 2.2, 10.3) **kullanılmayan** `tauri.conf.json` üzerinde yapılmış; sunucunun gerçekte gönderdiği CSP sıkı. `tauri.conf.json:250` ve `build-binaries.yml:89-95` atıfları geçersiz (dosyalar sırasıyla 31 ve 77 satır). |

Üç raporda tekrar eden kimlik doğrulama eksikliği (a1 K2, a2 K-1, a3 F1/F3) **H-01** ve **H-02** altında birleştirildi. Hakem sabitleri (a2 Y-7, a3 F4) **H-03** altında, yol hijyeni (a2 Y-2, a3 F5) **H-09** altında toplandı.

---

## 3. Doğrulanmış Bulgular (Nihai Karar)

Efor: **S** ≤ 1 gün, **M** 2-5 gün, **L** > 1 hafta.

### 3.1 KRİTİK

#### H-01. Hub, `/ws/agent` ve bridge tüneli kimlik doğrulamasız: uzaktan komut yürütme
- **Kaynak:** a2 K-1, a3 F1 + F3, a4 (dolaylı). **Karar: DOĞRULANDI.** **Nihai önem: KRİTİK.**
- **Kanıt:**
  - `crates/mirk-server/src/lib.rs:598`: `local_security_guard` yalnızca `DaemonMode::Local` iken çalışıyor. Hub modunda Host/Origin kontrolü dahil hiçbir denetim yok. Kodda token veya `Authorization` kontrolü bulunmuyor.
  - `lib.rs:2836-2860`: herhangi bir bağlantı `Register{agent_id}` mesajıyla agent olarak kaydoluyor. Aynı `agent_id` ile gelen kayıt eskisini `HashMap::insert` ile eziyor.
  - `lib.rs:337-343`: iş, `guard.values().next()` ile **rastgele ilk agent'a** gönderiliyor.
  - `lib.rs:2879-2960`: `JobCompleted` mesajında job ile session arasında eşleştirme yapılmıyor. Herhangi bir oturum için sahte sonuç gönderilebiliyor.
  - `crates/mirk-bridge/src/tunnel.rs:21`: `connect_async(&cfg.hub_ws_url)` token kullanmıyor, `ws://` bağlantısını da kabul ediyor. `tunnel.rs:67-100`: hub'dan gelen `ExecuteJob` doğrudan çalıştırılıyor.
  - `crates/mirk-bridge/src/executor.rs:165-191`: `verify_cmd`, `sh -c` veya `powershell -Command` ile çalıştırılıyor.
  - CLI'da varsayılan `--id workstation-local` (`crates/mirk-cli/src/main.rs:108`); birden fazla makine aynı kimlikle birbirinin kaydını eziyor.
- **Etki:** `mirkd --mode hub` adresine ulaşabilen herkes `/ws/client` üzerinden `DispatchToBridge{verify_cmd:"..."}` göndererek bağlı iş istasyonunda kullanıcı yetkisiyle komut çalıştırabilir. Sahte agent ise gelen istemleri ve kodu toplayabilir.
- **Düzeltme:** Hub modunda zorunlu bearer token (sabit zamanlı karşılaştırma) ve TLS (`wss://`) kullanılmalı. Token yoksa loopback dışı bind reddedilmeli. Agent için eşleştirme kodu veya paylaşılan sır, rastgele ve kalıcı `agent_id`, `job_id → agent_id` eşleme tablosu, ve agent tarafında `verify_cmd` için izin listesi ya da kullanıcı onayı eklenmeli. **Efor: L.**

#### H-02. Doğrulama ve onay kapısı istemci olaylarıyla atlanabiliyor
- **Kaynak:** a1 K2, a3 F3 (JobCompleted), a3 F14 (`--approver` serbest metin). **Karar: DOĞRULANDI.** **Nihai önem: KRİTİK** (Hub modunda uzaktan, Local modda her yerel süreçten).
- **Kanıt:**
  - `crates/mirk-core/src/protocol.rs:26`: `ClientWsRequest::ApplyEvent { session_id, event: SessionEvent }`. İstemci her olay türünü gönderebiliyor.
  - `lib.rs:2765-2772` (WS) ve `lib.rs:2647-2660` (REST `POST /api/v1/sessions/:id/events`): olay herhangi bir filtreden geçmeden `handle_apply_event` fonksiyonuna iletiliyor.
  - `crates/mirk-core/src/state_machine.rs:142-160`: `VerificationPassed{arbiter_score, needs_human_approval}` ve `ApproveAction{approver, origin}` alanlarının tamamı istemcinin beyanı. İmza, nonce veya kimlik yok.
  - UI ve CLI da onayı aynı ham uç noktadan gönderiyor (`apps/studio/public/app.js:1495, 1511`; `mirk-cli/src/main.rs:528-540`).
- **Etki:** Spesifikasyon §2.2 "Signed human confirmation" ve "mandatory hard gate" vaat ediyor. Gerçekte tek bir JSON mesajı (`{"type":"verification_passed","arbiter_score":100,...}` ya da `approve_action`) `git push` ve %95 kapısını geçiyor.
- **Düzeltme:** Olaylar `ExternalCommand` (Submit, Approve, Reject) ve `InternalEvent` (PlanReady, ExecutionFinished, Verification*) olarak ikiye ayrılmalı. Dış API yalnızca ilk grubu kabul etmeli. Onay için oturuma ve `transition_seq` değerine bağlı, tek kullanımlık, imzalı token kullanılmalı. `origin` bağlantı kimliğinden türetilmeli. **Efor: M.**

### 3.2 YÜKSEK

#### H-03. Hakem üretimde sabit girdilerle çalışıyor; `mirk audit` her zaman PASS veriyor
- **Kaynak:** a3 F4, a2 Y-7 (orkestratör), a1 O7. **Karar: DOĞRULANDI.**
- **Kanıt:**
  - `lib.rs:2893-2902`: `state_invariants_intact: true`, `step_budget_satisfied: true`, `router_feasible_and_optimal: true`, `safety_and_path_hygiene_ok: true`, `linter_warnings: 0`.
  - `crates/mirk-cli/src/main.rs:571-580`: `Audit` komutunun tüm girdileri sabit.
  - `crates/mirk-adapters/src/orchestrator.rs:141-150` de aynı şeyi yapıyor, ancak bu modül ölü kod (bkz. V-02).
- **Etki:** 100 puanın 50'si hiç ölçülmeden veriliyor. "95 kapısı" pratikte `exit_code == 0` kontrolüne indirgeniyor. README'de önerilen `cargo run -p mirk-cli -- audit` sahte bir rapor basıyor.
- **Düzeltme:** Girdiler gerçekten ölçülmeli: dokunulan dosyaların çalışma alanı içinde olup olmadığı, onaylanmış skill kümesi, bütçe, linter çıktısı. Ölçülemeyen boyutlar rubrikten çıkarılmalı. `audit` komutu ya "demo" olarak etiketlenmeli ya da kaldırılmalı. **Efor: M.**

#### H-04. CI'da test kapısı yok; sürüm imzasız ve checksum'sız
- **Kaynak:** a4 6.1-6.5. **Karar: DOĞRULANDI.**
- **Kanıt:** `.github/workflows/build-binaries.yml` 77 satırdan oluşan tek bir iş akışı. `on:` alanında yalnızca push (main/tag) ve manuel tetikleme var; **pull_request yok** (satır 3-7). `cargo test`, `clippy`, `fmt`, `audit` ve `deny` adımları yok. `needs: secret-scan` (satır 28) tek kapı. `permissions: contents: write` iş akışının tamamına verilmiş (satır 9-10). Action'lar SHA yerine tag'e sabitlenmiş. `--locked` kullanılmıyor (satır 60). SHA256SUMS ya da attestation üretilmiyor.
- **Düzeltme:** PR ve push ile tetiklenen bir `ci.yml` eklenmeli: fmt, `clippy -D warnings`, `test --workspace --locked`, 3 işletim sistemi matrisi. Sürüm job'ı `needs: [test, audit]` ile bu kapılara bağlanmalı. İzinler job seviyesine indirilmeli. `attest-build-provenance` ve SHA256SUMS eklenmeli. **Efor: S-M.**

#### H-05. Kurulum tedarik zinciri sabitlenmemiş
- **Kaynak:** a4 5.1-5.3. **Karar: DOĞRULANDI.**
- **Kanıt:**
  - `scripts/install.sh:8`: `curl ... sh.rustup.rs | sh -s -- -y`.
  - `install.sh:14` ve `install.ps1:11`: `cargo install --git ...mirk.git mirk-cli --force`. Tag, rev ve `--locked` yok.
  - `README.md` kurulum bölümü: `irm .../main/scripts/install.ps1 | iex` ve `curl .../main/... | bash`.
- **Düzeltme:** Sürüm etiketine sabitlenmeli ve `--locked` kullanılmalı. Tercihen CI'da üretilen, checksum'ı doğrulanmış hazır ikili indirilmeli. rustup kurulumu önce kullanıcıya sorulmalı. **Efor: S.**

#### H-06. Alt süreçlerde zaman aşımı yok; oturum EXECUTING durumunda kalıcı olarak kilitlenebiliyor
- **Kaynak:** a2 Y-1, O-14. **Karar: KISMEN** (bazı yollarda zaman aşımı var: `providers.rs:810-841` `claude auth status`, `:1485` 600 s, `:1559` 20 s).
- **Kanıt:** Zaman aşımı olmayan yollar: `executor.rs:145` (`child.wait()`), `providers.rs:1627` (`run_claude_print`), `:2058` (Codex), `:2089` (Gemini), `:2134` (Antigravity), `:474` (senkron `--version`).
- **Etki:** Takılan bir CLI, oturumu EXECUTING durumunda bırakır. Sıradaki (FIFO) komutlar sonsuza dek bekler. Bridge tarafında iptal komutu da yok.
- **Düzeltme:** Her alt sürece `tokio::time::timeout` ve `child.kill()` eklenmeli. `ServerToAgentCommand::Cancel` tanımlanmalı. Senkron çağrılar `spawn_blocking` içine alınmalı. **Efor: M.**

#### H-07. Local modda bind koruması ve oturum token'ı yok
- **Kaynak:** a3 F2, F6, F12. **Karar: KISMEN.** Varsayılan bind `127.0.0.1` ve güvenli. SECURITY.md "aynı kullanıcı hesabı" sınırlamasını zaten kabul ediyor. Ancak `MIRK_BIND=0.0.0.0` hiçbir uyarı vermeden kabul ediliyor ve Host başlığı yalnızca metin olarak kontrol ediliyor.
- **Kanıt:** `crates/mirk-server/src/main.rs:24-25` ve `mirk-cli/src/main.rs:87, 98` (`env = "MIRK_BIND"`). `lib.rs:565-590`'da `local_request_allowed` fonksiyonu başlıksız ya da `Host: 127.0.0.1` yazan her istemciyi kabul ediyor. Deney yapılmadı; durum kod okumasıyla doğrulandı. Sonuç olarak LAN'daki bir saldırgan Host başlığını taklit ederek installer, login ve bridge uç noktalarına (H-01 zinciri) ulaşabilir.
- **Düzeltme:** Local modda loopback dışı bind reddedilmeli. Açılışta rastgele bir oturum token'ı üretilip (0600 dosya + UI'a gömülü) durum değiştiren uç noktalarda zorunlu tutulmalı. **Efor: M.**

#### H-08. Sırlar log'a, tünel akışına ve diff'e redakte edilmeden gidiyor; redaktörde boşluklar var
- **Kaynak:** a2 Y-4, O-5, O-21f, a3 F11. **Karar: DOĞRULANDI** (deneyle).
- **Kanıt:**
  - Deney sonucu: `redact_sensitive_text` şu dört girdiyi **değiştirmeden** geçirdi: `password: correcthorsebatterystaple`, `postgres://admin:S3cretPass@db:5432/x`, `sk-abcdefghijklmnopqrstuvwxyz`, `Cookie: session=...`. Rakam şartı `crates/mirk-bridge/src/session_importer.rs:172, 238, 398` satırlarında.
  - `tunnel.rs:84-89` StreamChunk satırları redakte edilmiyor.
  - `tunnel.rs:54` ve `lib.rs:2829` ham çerçeveyi log'a yazıyor.
- **Etki:** SECURITY.md'deki "Secrets are redacted before storage" iddiası kısmen yanlış.
- **Düzeltme:** URL kullanıcı bilgisi, Cookie, tırnaksız yüksek entropili değerler ve harf-only `sk-` için kurallar eklenmeli. Gönderimden önce tek noktadan redaksiyon yapılmalı. Log'a yalnızca tür ve uzunluk yazılmalı. Redaktör gitleaks kural setiyle çapraz test edilmeli. **Efor: M.**

### 3.3 ORTA

| ID | Bulgu (kaynak) | Karar | Kanıt | Düzeltme | Efor |
|---|---|---|---|---|---|
| H-09 | Yol hijyeni yüzeysel: `..` sözcüksel olarak çözülüyor, izin listesi yok, `create_thread` hiç kontrol etmiyor (a2 Y-2, a3 F5) | KISMEN | Deney: `is_path_hygienic("/home/u/../../etc") == true` (`path_norm.rs:124-141, 229-236`). Sunucu dispatch'te kontrol ediyor (`lib.rs:312`), ama `create_thread_handler` (`lib.rs:1240-1248`) etmiyor. `/etc` ve `~/.ssh` "hijyenik" sayılıyor. | Ham girdide `..` reddedilmeli, `canonicalize` + izinli kök kontrolü yapılmalı | M |
| H-10 | Terminal FAILED durumundan sonra gelen yeni görev kuyruğu atlıyor (FIFO ihlali); FAILED'da otomatik drain yok (a1 Y1, Y2) | DOĞRULANDI | Deney: kuyrukta t2 varken FAILED sonrası gelen t3 doğrudan PLANNING'e geçti (`state_machine.rs:246-248`). Sunucu yalnızca Completed ve RolledBack için drain yapıyor (`lib.rs:284-299`). | Terminal reset sonrası kuyruk doluysa yeni komut kuyruğa alınmalı; atomik `settle()` yazılmalı | S |
| H-11 | Silinen sohbetin oturum, kuyruk ve geçiş verisi diskte kalıyor (a1 Y8) | DOĞRULANDI | `mirk-store/src/lib.rs:587-599` yalnızca `chat_threads` siliyor. `sess-{thread_id}` snapshot'ındaki istemler kalıyor (`lib.rs:448`). | Aynı transaction içinde `sessions`, `pending_queue`, `state_transitions` ve `arbiter_audits` silinmeli | S |
| H-12 | Devre kesici yükselttikten sonra `ApproveAction` doğrulanmamış işi COMPLETED yapıyor (a1 Y4) | DOĞRULANDI | `state_machine.rs:438-460` | `verification_overridden` bayrağı ve denetim kaydı eklenmeli, ya da ayrı bir terminal durum tanımlanmalı | S |
| H-13 | Onay kara listesi ve görev sınıflandırıcısı alt dize eşleşmesi kullanıyor (a1 O6, O6b) | DOĞRULANDI | `router.rs:200-211` (`truncate`, `rm -r`, `--no-verify` listede yok); `"ui"` → b**ui**ld/g**ui**de (`router.rs:240`) | Kelime sınırıyla eşleşme; onayda izin listesi yaklaşımı (varsayılan: onay gerekli) | M |
| H-14 | Token tahmincisi CJK için 5 kat eksik sayıyor, bu da "%100 bütçe uyumu" iddiasını geçersiz kılıyor (a1 Y7) | DOĞRULANDI | Deney: 100 CJK karakteri → 20 token (`token_engine.rs:15-33`) | Güvenlik payı eklenmeli; sağlayıcı tokenizer'ı ile doğrulanmalı | S |
| H-15 | AST iskeletleştirici bozuk çıktı üretiyor (a1 Y6) | DOĞRULANDI (kod okuması + a1 deneyi) | `token_engine.rs:127-138`: depth-1'de `ends_with(';')` gövde satırlarını tutuyor, string içindeki `{` sayacı bozuyor | tree-sitter ya da string/yorum farkındalıklı tokenizer; golden testler | M |
| H-16 | İstem argv ile veriliyor: `ps` ile görünüyor, bayrak enjeksiyonu ve uzunluk sınırı sorunu var (a2 Y-11) | DOĞRULANDI ve genişletildi | `executor.rs:60-90`: Claude dahil tüm motorlar argv kullanıyor. `providers.rs:2043-2049, 2081-2084, 2127-2130` | Stdin ya da `--` ayırıcı kullanılmalı | S |
| H-17 | `/tmp` altında öngörülebilir dosya adı (symlink ve eşzamanlılık yarışı) (a2 Y-5) | DOĞRULANDI (önem düşürüldü) | `session_importer.rs:1185`. Linux'ta `protected_symlinks` riski hafifletiyor, ama eşzamanlı yüklemeler aynı dosyayı ezebiliyor | Doğrudan `&str` ayrıştırılmalı ya da `tempfile` kullanılmalı | S |
| H-18 | Codex `config.toml` ayrıştırması sahte model üretiyor (a2 O-13) | DOĞRULANDI | `providers.rs:686`: `strip_prefix("model")` ifadesi `model_reasoning_effort = "high"` satırını da yakalıyor ve "OpenAI (high)" modeli oluşuyor | `toml` crate'i ile yalnızca üst düzey `model` anahtarı okunmalı | S |
| H-19 | POSIX'te `/c/...` biçimindeki gerçek yollar bozuluyor (a2 O-3) | DOĞRULANDI | Deney: `/c/data` (Posix) → `/mnt/c/data` (`path_norm.rs:97-110`) | MSYS dönüşümü yalnızca GitBash bağlamında yapılmalı | S |
| H-20 | 1 GiB'lık export yükleme sınırı tamamen bellekte; sınırsız kanallar; hız sınırı yok (a2 O-10, a3 F7) | DOĞRULANDI | `lib.rs:485, 1903`; `claude_export.rs:16`; `lib.rs:2671, 2810` (unbounded) | 128-256 MiB sınır, akışlı ayrıştırma, sınırlı kanal, WS boyut sınırı | M |
| H-21 | Store async bağlamda bloklayan `std::Mutex<Connection>` kullanıyor; checkpoint hatası yutuluyor (a1 O15) | DOĞRULANDI | `mirk-store/src/lib.rs:96, 103` | `spawn_blocking`, özel DB thread'i ya da havuz | M |
| H-22 | Varsayılan DB yolu çalışma dizinine göreli ve SECURITY.md ile çelişiyor (a3 F16) | DOĞRULANDI | `mirk-server/src/main.rs:26` ve `mirk-cli/src/main.rs:100`'de `.mirk/mirk.db`; SECURITY.md `~/.mirk/mirk.db` diyor | Varsayılan `default_user_db_path()` olmalı | S |
| H-23 | Üçüncü taraf OAuth token'ları (Claude/Gemini) belgelenmemiş dahili uç noktalara gönderiliyor (a2 Y-6) | KISMEN (SECURITY.md "usage-limit checks" ifadesiyle bunu açıklıyor) | `usage.rs:124-150, 325-347` | Açık kullanıcı onayı; kırılganlık ve kullanım şartları notu | S |
| H-24 | Devsly OAuth/PKCE yarım: callback rotası, token değişimi ve saklama yok (a2 K-2, a3 F16) | KISMEN (Kritik → Orta: akış hiç tamamlanmadığı için sızan token yok) | `devsly_mcp.rs:12-40` (`code_verifier` serileştiriliyor); `/oauth/callback` hiçbir yerde tanımlı değil; `lib.rs:2576` | Ya tamamlanmalı (loopback dinleyici, `state` doğrulama, anahtarlık) ya da README'den çıkarılmalı | L |
| H-25 | Erişilebilirlik: `--text-muted` kontrastı AA'yı geçmiyor, reduced-motion kapsamı dar, focus-trap ve focus-visible eksik (a4 3.1-3.8) | DOĞRULANDI | Hesap: #71717A/#18181C = 3.66:1, /#212126 = 3.32:1 (`styles.css:28`); `styles.css:2300-2306` yalnızca 3 seçiciyi kapsıyor | Token rengi düzeltilmeli, global `:focus-visible`, `<dialog>.showModal()`, global reduced-motion | M |
| H-26 | Lisans: BenchLM verisi (CC BY-NC 4.0) GPL-3.0 kaynak koduna gömülü (a2 O-17g, a4 8.2) | KISMEN (hukuki görüş gerekiyor) | `README.md` Attribution bölümü; `embedded_benchlm_catalog` | Veriyi ayrı dosyaya taşıyıp lisans notu eklemek; `GPL-3.0-only` veya `-or-later` seçimi | S |

### 3.4 DÜŞÜK

| ID | Bulgu (kaynak) | Karar | Kanıt / not | Efor |
|---|---|---|---|---|
| H-27 | NaN veya aralık dışı Hakem skoru kapıyı geçiyor (a1 K1) | KISMEN (Kritik → Düşük) | Süreç içinde doğru: NaN → `Completed` (deney, `state_machine.rs:404`). **Ancak** JSON NaN/1e999 değerlerini reddediyor (deney: `number out of range`). İstemci zaten doğrudan 100 gönderebildiği için asıl sorun H-02. Yine de `(95..=100).contains` ile doğrulama eklenmeli. | S |
| H-28 | Skor < 95 olunca devre kesici atlanıyor ve EXECUTING'e dönülüyor (a1 Y3) | KISMEN (Yüksek → Düşük) | Sunucu, başarısızlıkta zaten `VerificationFailed` + breaker yolunu kullanıyor (`lib.rs:2925-2958`). Bu dal yalnızca H-02 üzerinden tetiklenebiliyor. | S |
| H-29 | SQLite DEFERRED transaction (a1 Y5) | KISMEN (Yüksek → Düşük) | Pratikte DB başına tek süreç var (Studio `~/.mirk`, mirkd `./.mirk`, CLI ise HTTP kullanıyor). Sonuç kayıp güncelleme değil, `BUSY` hatası. `IMMEDIATE` kullanmak ucuz bir iyileştirme. | S |
| H-30 | Gemini API anahtarı URL'de (a2 Y-10) | KISMEN (Yüksek → Düşük) | `sdk.rs:251` doğru, ancak `MultiProviderSdkDispatcher` hiçbir yerden çağrılmıyor (ölü kod). | S |
| H-31 | Graceful shutdown yok (a3 F9) | DOĞRULANDI | `lib.rs:662`. WAL zaten dayanıklı; etki, alt süreçlerin ve WS bağlantılarının kontrolsüz kesilmesi. | S |
| H-32 | `expect` ile panic yolu (a3 F8) | KISMEN | `lib.rs:1519`. Değişmez koşul pratikte sağlanıyor; panic yalnızca o bağlantıyı düşürüyor. | S |
| H-33 | CLI'da HTTP durum kodu kontrolü, timeout ve URL kodlaması yok; CLI'da 0 test (a3 F14) | DOĞRULANDI (örneklemle) | `mirk-cli/src/main.rs:498-541` | M |
| H-34 | gitleaks izin listesi aşırı geniş (`agei` stopword'ü, `api_model_id` satır regex'i) (a4 9.1) | DOĞRULANDI | `.gitleaks.toml:7-33` | S |
| H-35 | `quote_shell_arg` "enjeksiyonsuz" iddiası yanlış (PowerShell akıllı tırnak, cmd `%`/`^`) (a2 Y-3) | DOĞRULANDI (Yüksek → Düşük) | `path_norm.rs:217-226`. Yalnızca yazdırma amacıyla kullanılıyor (`mirk-cli/src/main.rs:484`). | S |
| H-36 | Sürüm ve tasarım tutarsızlıkları: `tauri.conf` 0.1.0 iken workspace 0.3.1, spec ölçüleri ve renkleri CSS'ten farklı, Türkçe ve İngilizce karışık (a4 2.4, 4.1-4.6, 5.6, 7.x) | DOĞRULANDI | `tauri.conf.json:4`; `scripts/install.sh` Türkçe | S |

**Kabul edilen ama tek tek yeniden doğrulanmayan orta ve düşük bulgular** (spec parametre farkları dışında örneklemle kontrol edildi; büyük ölçüde makul): a1 O3-O5, O8-O14, O16-O21, D1-D8; a2 O-1, O-2, O-4, O-6 – O-9, O-11, O-12, O-15, O-16, O-18 – O-24, D-1 – D-13; a3 F10, F13, F15; a4 1.2-1.5, 3.9-3.13, 5.4-5.7, 6.8-6.10, 8.3-8.5, 10.2, 11.x. Bunların toplu nihai önemi **Orta/Düşük**. Bir kısmı (O-18, O-19, O-20) aşağıdaki §5 vaat/gerçek tablosuna taşındı.

---

## 4. Reddedilen ve Önemi Düzeltilen İddialar

| Analist iddiası | Karar | Gerekçe |
|---|---|---|
| a4 2.1: CSP'de `object-src`, `base-uri`, `form-action` ve `frame-ancestors` yok | **REDDEDİLDİ** | İncelenen `apps/studio/src-tauri/tauri.conf.json` **hiç kullanılmıyor**: Cargo.toml, main.rs ve capabilities yok, CI'da da Tauri yok. Sunucunun gönderdiği gerçek CSP (`lib.rs:534-538`) bu direktiflerin hepsini içeriyor ve `object-src 'none'; base-uri 'none'; frame-ancestors 'none'` olarak ayarlı. |
| a4 2.2 / 10.1: CSP Google Fonts ve devsly.io'ya izin veriyor, bu SECURITY.md ile çelişiyor | **REDDEDİLDİ** (yalnızca ölü konfigürasyon) | Etkin CSP `connect-src` değerini loopback ile sınırlıyor. "UI üçüncü taraf font yüklemiyor" iddiası doğru. Ölü dosyanın silinmesi ayrı bir hijyen işi (V-07). |
| a4 10.3: İki CSP birbiriyle çelişiyor | **REDDEDİLDİ** | Yalnızca biri etkin. SECURITY.md'deki "cross-origin isolation" ifadesi için küçük bir not: COEP gönderilmiyor (COOP ve CORP gönderiliyor). |
| a4 6.6: Matris job'larında `action-gh-release` yarış koşulu ve mükerrer sürüm riski | **REDDEDİLDİ** | Action aynı tag'e paralel yüklemeyi destekliyor. Gerçek eksiklik `--locked` ve toolchain sabitlemesi; bu H-04 altında ele alındı. |
| a1 K1 (Kritik) | Düşürüldü → Düşük (H-27) | NaN ağ üzerinden taşınamıyor (deneyle doğrulandı). |
| a2 K-2 (Kritik) | Düşürüldü → Orta (H-24) | OAuth akışı tamamlanamadığı için ele geçirilebilecek bir token yok. Sorun "vaat ile gerçek" kategorisinde. |
| a1 Y3, Y5; a2 Y-3, Y-10 (Yüksek) | Düşürüldü → Düşük | Sırasıyla: sunucu yolu hafifletiyor; tek süreç kullanılıyor; fonksiyon yalnızca yazdırmada kullanılıyor; kod ölü. |
| a2 Y-6, Y-5 (Yüksek) | Düşürüldü → Orta | SECURITY.md kısmen açıklıyor; `protected_symlinks` riski hafifletiyor. |
| a2 Y-7, Y-8 (orkestratör güvenliği) | Birleştirildi → V-02 | `StepOrchestrator` üretimde hiç kullanılmıyor. Güvenlik etkisi yok, sorun "ölü kod ve sahte iddia". |
| a4 6.7: Linux/macOS "Mirk-Studio" bir stub | KISMEN | `studio_win.rs:465-473` daemon'u başlatıp tarayıcıyı açıyor; çalışıyor, ancak yerel pencere değil. Varlık adlandırması yanıltıcı. |
| a2 "Claude yolu stdin ile çözülmüş" | Düzeltildi | Bridge yürütücüsünde Claude da argv kullanıyor (`executor.rs:62-73`). H-16'nın kapsamı genişletildi. |
| a3 F8: panic tokio görevini çökertiyor | KISMEN | Panic yalnızca ilgili bağlantıyı düşürüyor, daemon ayakta kalıyor. |
| a4 8.1: bağımlılıklar bayat | DOĞRULANAMADI | Ağ olmadan `cargo outdated` çalıştırılamadı. Dependabot önerisi geçerliliğini koruyor. |
| Satır numarası hataları | Düzeltildi | a2 `executor.rs:275-411` (dosya 254 satır), a1 `protocol.rs:392` (doğrusu `:26`), a4 `tauri.conf.json:250` (doğrusu `:22`), `build-binaries.yml:89-95` (dosya 77 satır). |

---

## 5. README/Docs Vaatleri ile Gerçek Kod Arasındaki Fark

| # | Vaat | Gerçek | Karar | Kanıt |
|---|---|---|---|---|
| V-01 | Spesifikasyon §7: "Composite System Score **97.6/100** APPROVED"; State Machine 99.0, Router 97.5, Token Engine 98.0 | Kendi kendine verilmiş puan; hiçbir ölçüm ya da Hakem çıktısı repoda yok. FIFO ihlali (H-10), istemcinin atlatabildiği kapı (H-02) ve bozuk iskelet çıktısı (H-15) varken verilmiş. `DESIGN_AND_ANIMATION_SPEC.md:43` "100/100" diyor, oysa kontrast AA'yı bile geçmiyor (H-25). | **Sahte skor iddiası** | `docs/ARCHITECTURE_AND_MATH_SPEC.md:218-227` |
| V-02 | "Phase 4 Closed-Loop Verification Orchestrator" | `StepOrchestrator` yalnızca kendi birim testlerinde kullanılıyor. Gerçek bir `StepExecutor` implementasyonu yok; Hakem girdileri sabit. | **Ölü kod** | `grep StepOrchestrator`: yalnızca `orchestrator.rs` ve `lib.rs` re-export |
| V-03 | "Anthropic/Gemini/OpenAI/Ollama SDKs"; Cargo açıklaması "OpenRouter/DeepSeek" diyor | `MultiProviderSdkDispatcher` hiçbir yerden çağrılmıyor. Gerçek yol CLI alt süreçleri. DeepSeek ve OpenRouter yok. | **Ölü kod** | `grep`: yalnızca `sdk.rs` ve `lib.rs`; `mirk-adapters/Cargo.toml:7` |
| V-04 | "Devsly MCP OAuth 2.1 + PKCE", "16 tools" | Yalnızca PKCE URL'i üretiliyor; callback, token değişimi ve saklama yok. `DevslyMcpClient` kullanılmıyor. `tools/list` çağrılmıyor ve yaklaşık 5 araç boş şemaya düşüyor. | **Stub** | `devsly_mcp.rs:22-40`, `:107-110`; `/oauth/callback` tanımlı değil |
| V-05 | "Beta-Binomial online learning (λ=0.98)", "EWMA latency", "Laplace telemetry" | `record_outcome` yalnızca ölü orkestratörden çağrılıyor. `engine_posteriors` yazılıyor ama yönlendirmede hiç okunmuyor. Skill telemetrisi yüklenmiyor. EWMA yok, sabit 8000 ms kullanılıyor. Öğrenme döngüsü üretimde **hiç çalışmıyor**. | **Ölü kod / stub** (a1 Y9 yükseltildi) | `router.rs:448-449, 861-883`; `orchestrator.rs:218, 257` |
| V-06 | "ACID SQLite WAL + **PostgreSQL** schema migrations" | PostgreSQL sürücüsü yok (tek bağımlılık `rusqlite`). `001_init_postgres.sql` SQLite şemasından sapmış ve kullanılmıyor. Migration takibi (`user_version`) yok. | **Sahte iddia** | `crates/mirk-store/Cargo.toml`; `migrations/` |
| V-07 | "apps/studio (Web + **Tauri v2**) .exe/.msi, .app/.dmg, .AppImage/.deb" | `src-tauri/` içinde yalnızca 31 satırlık `tauri.conf.json` var. Gerçek kabuk Windows'a özgü wry/tao (`studio_win.rs`). CI yalnızca `.exe` ve tarayıcı başlatıcı üretiyor. | **Ölü konfigürasyon / sahte iddia** | `apps/studio/src-tauri/`; `build-binaries.yml:34-48` |
| V-08 | "Signed human confirmation", "mandatory ≥95 hard gate" | İmza yok; kapı istemci beyanına dayanıyor (H-02); Hakem girdileri sabit (H-03). | **Sahte iddia** | §3.1 |
| V-09 | Spesifikasyon ağırlık ve parametreleri (CriticalCode 0.62/0.23/0.08/0.07; skill α/β/γ = 0.58/0.30/0.12, θ = 0.38, k∈[3,5]) | Kod: 0.72/0.20/0.04/0.04 ve 0.44/0.24/0.18/0.14; α/β/γ = 0.68/0.25/0.07, θ = 0.22, k = 3 | **Sapma** | `router.rs:128-129`; `skills.rs:357-361`; spec `:132-133` |
| V-10 | "AST skeletonization, strict knapsack, KV-prefix pinning, <450 token StateCapsule" | Satır tabanlı, hatalı bir iskeletleyici; açgözlü (greedy) paketleme; yalnızca 8 baytlık bir hash; capsule'de sınır yok. | **Kısmi / stub** | `token_engine.rs:127, 215-243, 313-347` |
| V-11 | Handoff capsule ile "yaklaşık %94 daha az token" | Tasarruf yüzdesi `clamp(15.0, 98.5)` ve `.max(240)` ile yapay olarak sınırlanıyor. | **Kurgu metrik** | `session_importer.rs:1216, 1262` |
| V-12 | Antigravity sağlayıcısı ve `(Model*, Effort*)` yönlendirmesi | Antigravity çağrıları `claude` veya `gemini` CLI'ına gidiyor. `effort` parametresi yok sayılıyor (`let _ = effort;`). | **Yer tutucu** | `providers.rs:2055, 2104-2166` |
| V-13 | SECURITY.md: "server only listens on 127.0.0.1", "`~/.mirk/mirk.db`", "secrets redacted", "outbound only: provider/BenchLM/installer/Ollama" | `MIRK_BIND` ile kısıt yok, Hub modu korumasız; mirkd DB yolu çalışma dizinine göreli; redaktörde boşluklar var; devsly.io ve github.com yönlendirmeleri listede yok. | **Kısmen yanlış** | H-07, H-22, H-08; `lib.rs:742, 2576` |
| V-14 | "cargo test --workspace" kalite güvencesi | 48 test geçiyor, ancak CI bunları çalıştırmıyor. mirk-cli'da 0, mirk-store'da 2 test var. | **Eksik** | H-04 |

**Doğru olan vaatler** (hakkı verilmeli): `#[forbid(unsafe_code)]` (workspace lints), `EXECUTING→COMPLETED` yasağı (hem FSM'de hem DB `CHECK` kısıtında), Host/Origin/Sec-Fetch-Site koruması (Local mod), sıkı CSP ve güvenlik başlıkları, `secure_delete` + WAL truncate, unix'te 0600/0700 izinleri, provider bağlantısı kesilince içe aktarılan geçmişin silinmesi, `claude --resume` oturum kimliği doğrulaması (`is_safe_session_id`).

---

## 6. İyi Yapılanlar

- **Bellek ve tip güvenliği:** Workspace genelinde `unsafe` yasak. Üretim kodunda `unwrap`/`panic` neredeyse yok (tek `expect`: `lib.rs:1519`). `cargo clippy` uyarısız.
- **Testler yeşil:** 48 testin tamamı geçiyor. Uçtan uca testler WS durum makinesini, FIFO'yu, bridge→CLI akışını, içe aktarmayı ve export yüklemeyi kapsıyor.
- **SQL güvenliği:** Tüm sorgular parametreli. `foreign_keys=ON`, `busy_timeout`, WAL, `secure_delete` açık. Geçiş kısıtı DB seviyesinde de uygulanıyor.
- **Tarayıcı saldırı yüzeyi:** DNS-rebinding ve CSRF korumaları (Local mod), WS upgrade'in de guard'dan geçmesi, sıkı CSP (`script-src 'self'`, `object-src 'none'`, `frame-ancestors 'none'`), `nosniff`, `XFO`, `COOP`, `CORP`.
- **UI XSS hijyeni:** `app.js` içindeki tüm `innerHTML` interpolasyonları `escapeHtml` ile kaçışlanıyor; markdown önce escape edilip sonra whitelist'ten geçiriliyor.
- **Alt süreç disiplini:** Kabuk yalnızca `verify_cmd` ve resmi installer için kullanılıyor. `run_claude_print` istemi stdin ile gönderiyor. Oturum kimlikleri doğrulanıyor. `kill_on_drop` kullanılıyor.
- **Redaktör kalitesi:** Çok baytlı karakter sınırlarına dikkat ediyor ve geniş bir sağlayıcı token kümesini kapsıyor (boşlukları olsa da).
- **Mimari:** Katmanlama net (core / store / adapters / bridge / server / cli). Kahn topolojik sıralaması ve döngü tespiti doğru. Beta güncellemesi ve LCB formülleri doğru (yalnızca bağlanmamışlar).
- **Repo hijyeni:** `Cargo.lock` takipte; `.gitignore` `*.db`, `.env*` ve anahtarları dışarıda bırakıyor; push'ta gitleaks taraması var.

---

## 7. Olgunluk Puanı: **44 / 100**

| Boyut | Ağırlık | Puan | Gerekçe |
|---|---|---|---|
| Güvenlik | %25 | 30 | Local mod tarayıcı korumaları iyi. Ancak Hub ve tünel RCE (H-01), istemci tarafından atlatılabilen onay kapısı (H-02), redaksiyon boşlukları ve sabitlenmemiş kurulum zinciri var. |
| Çekirdek doğruluk (FSM, router, token) | %20 | 60 | FSM temeli sağlam, ama FIFO ihlali, NaN/aralık doğrulaması eksikliği, bozuk iskeletleyici, CJK tahmini ve alt dize sınıflandırması sorunlu. |
| Test ve CI | %15 | 30 | 48 yeşil test var ama CI çalıştırmıyor. CLI'da 0 test, store'da 2 test. Sürüm kapısı yok. |
| Vaat / dokümantasyon dürüstlüğü | %15 | 25 | Kendine verilmiş 97.6 puanı; 5 büyük ölü/stub bileşen; SECURITY.md'de çelişkiler. |
| Kod kalitesi ve bakım | %15 | 70 | Temiz Rust, clippy uyarısız, `unsafe` yok. Ancak 3111 satırlık `lib.rs` ve 2302 satırlık `providers.rs` monolitik; yutulan hatalar (`let _ =`); migration sistemi yok. |
| UI / UX / a11y | %10 | 60 | XSS hijyeni ve tema iyi. Kontrast, focus, ARIA ve reduced-motion eksik. i18n yok. |
| **Ağırlıklı toplam** | | **44.25 ≈ 44** | |

**Projenin kendi iddiası olan 97.6/100 ile karşılaştırma:** İddia edilen puan, spesifikasyonun (formüllerin) kendisine verilmiş. Uygulamaya verilmiş bir puan değil, ve rubrik maddelerinin yarısı sabit `true` ile dolduruluyor. Projenin kendi kuralı "≥95 değilse geçmez" olduğuna göre, mevcut kod tabanı kendi kapısından **geçemez**. Yalnızca §3.1-3.2'deki maddelerin kapatılması bile puanı yaklaşık 65-70'e taşır.

---

## 8. Önceliklendirilmiş Yol Haritası

### Hemen (0-3 gün)
1. **Hub modunu devre dışı bırakmak ya da korumak (H-01):** Token yoksa `--mode hub` ve loopback dışı bind reddedilmeli. Agent tarafında `verify_cmd` için onay/izin listesi ve `wss://` zorunluluğu getirilmeli. *(M)*
2. **Olay API'sini daraltmak (H-02):** WS `ApplyEvent` ve REST `/events` uç noktaları yalnızca Approve/Reject kabul etmeli; `Verification*` ve `ExecutionFinished` olayları yalnızca sunucu içinden üretilmeli. *(S-M)*
3. **Sahte iddiaları geri çekmek (V-01, V-03 – V-08):** Spec §7 skor tablosu kaldırılmalı veya "hedef" olarak etiketlenmeli. README'deki Tauri, PostgreSQL, OAuth ve SDK ifadeleri gerçeğe uydurulmalı. `mirk audit` "demo" olarak etiketlenmeli. *(S)*
4. **CI'a test kapısı (H-04):** PR ve push ile tetiklenen fmt + clippy + test + `--locked`; sürüm job'ı buna bağlanmalı; izinler daraltılmalı. *(S)*
5. **Kurulumu sabitlemek (H-05):** tag + `--locked`; README'deki kurulum komutları sürüm etiketine bağlanmalı. *(S)*

### 2 hafta
6. Hakem girdilerini gerçekten ölçmek (H-03); `arbiter_score` için aralık doğrulaması (H-27). *(M)*
7. Tüm alt süreçlere zaman aşımı ve iptal (H-06); sınırlı kanallar, export sınırı, WS boyut sınırı (H-20). *(M)*
8. Local oturum token'ı ve bind koruması (H-07); yol izin listesi + `canonicalize` (H-09). *(M)*
9. Redaktör boşlukları; tünel ve diff çıktısının redaksiyonu; log'da içerik yerine yalnızca uzunluk (H-08). *(M)*
10. Fonksiyonel hatalar: FIFO/settle (H-10), `delete_thread` sonrası artık veriler (H-11), Codex config (H-18), `/c/` yolu (H-19), stdin ile istem gönderme (H-16), DB yolu (H-22). *(S, her biri)*

### 1-2 ay
11. Öğrenme döngüsünü bağlamak ya da kaldırmak (V-05): router sonuçlarını kalıcı hale getirmek, `engine_posteriors` değerini Q'ya bağlamak, EWMA eklemek. *(L)*
12. Orkestratörü async yapıp gerçek yürütücüye bağlamak ya da silmek (V-02); SDK dağıtıcısı ve Devsly istemcisi için aynı karar (V-03, V-04). *(L)*
13. Token motoru: tree-sitter iskeletleyici ve tokenizer tabanlı sayım, golden testler (H-14, H-15). *(L)*
14. Store: `spawn_blocking`/havuz, `user_version` migration'ları, snapshot şema sürümü; ya PostgreSQL gerçekten eklenmeli ya da dosya silinmeli (H-21, V-06). *(L)*
15. Sürüm imzalama ve attestation, Dependabot, `cargo-deny`, CHANGELOG ve CONTRIBUTING (a4 §6, §11). *(M)*
16. Erişilebilirlik paketi ve i18n altyapısı (H-25, a4 §7); `app.js` (2549 satır) ve `lib.rs` (3111 satır) dosyalarının modüllere bölünmesi. *(L)*

---

*Doğrulama deneyleri (proje dışında, scratchpad):* JSON üzerinden NaN ve 1e999 reddediliyor. FAILED sonrası t3 kuyruğu atlıyor. NaN süreç içinde `Completed` üretiyor. `is_path_hygienic("/home/u/../../etc") = true`. `/c/data` (Posix) → `/mnt/c/data`. Redaktör 4 örneği redakte etmeden geçiriyor. 100 CJK karakteri → 20 token. Kontrast oranları WCAG formülüyle hesaplandı.
