# Model Keşfi Tasarımı (Hakem Kararı)

> Durum: Karar belgesi. Henüz kod değişikliği yok.
> Tarih: 2026-12-07 · Kapsam: `mirk-bridge`, `mirk-core`, `mirk-store`, `mirk-server`, `mirk-adapters`, `apps/studio`

## 0. Özet karar

1. **Sabit listeler artık birincil kaynak değil, yalnızca yedek (fallback).** Her sağlayıcı için bir `ModelDiscovery` uygulaması yazılır. API anahtarı varsa resmi "list models" uç noktası kullanılır. Yalnızca CLI ile bağlanılmışsa CLI'nin kendi yerel önbelleği okunur. O da yoksa takma adlardan (alias) oluşan küçük bir yedek liste kullanılır ve bu liste arayüzde **"canlı değil"** olarak işaretlenir.
2. **Uydurma skorlar kaldırılır.** `ProviderModelSpec` içindeki `overall/coding/reasoning` alanları `Option<f64>` olur. Skor yalnızca BenchLM kataloğuyla eşleşmeden gelir. Eşleşmeyen modelin skoru `None` olur ve router onu `Unrated` kanıt düzeyiyle, açıkça cezalı bir öncülle (prior) değerlendirir.
3. **Keşfedilen modeller store'a gerçekten yazılır.** `connected_models` tablosu sağlayıcı, API kimliği, görünen ad, bağlam penceresi, kaynak, `available` ve `last_seen_at` alanlarıyla genişletilir. Router'ın "bağlı modeller" filtresi bugün fiilen devre dışı (§1.4); bu düzeltilir.
4. Keşif sonucu TTL ile önbelleklenir (başarılıysa 15 dk, başarısızsa 60 sn). Sağlayıcılar paralel sorgulanır. Hata olursa son başarılı liste, o da yoksa yedek liste kullanılır. Anahtar ya da bağlantı gidince modeller silinmez, `available=0` yapılır; kullanıcının açma/kapama tercihi korunur.

---

## 1. Mevcut akışın haritası

### 1.1 Model listeleri nerede üretiliyor

| Sağlayıcı | Fonksiyon (`crates/mirk-bridge/src/providers.rs`) | Kaynak | Skor |
|---|---|---|---|
| Antigravity | `build_antigravity_models()` (≈565) | 6 sabit kayıt | uydurma |
| Claude Code | `build_claude_models(home)` (≈500) | 3 sabit + `~/.claude/settings.json` içindeki `model` | uydurma (özel modele sabit 93/94/93) |
| OpenAI Codex | `build_codex_models(home)` (≈642) | 3 sabit + `~/.codex/config.toml` içinde `model*=` ile başlayan satırlar | uydurma (özel modele 93.5/95/93.5) |
| Gemini | `build_gemini_models()` (≈713) | 3 sabit | uydurma |
| Ollama | `probe_ollama_models_live()` (≈754) | **canlı** `GET http://127.0.0.1:11434/api/tags`, 320 ms | sabit 81.5/83/80, bağlam sabit 128K |

Ek gözlemler:
- Codex ayrıştırıcısı `model` ile başlayan **her** anahtarı (`model_provider`, `model_reasoning_effort` vb.) model kimliği sanıyor. Örneğin `model_reasoning_effort = "high"` satırından "high" adlı bir model üretilir. Bu bir hata.
- Ollama keşfi `OLLAMA_HOST`'u yok sayıyor ve adresi sabit tutuyor. Oysa `sdk.rs::call_ollama_local` `OLLAMA_HOST`'u kullanıyor; ikisi tutarsız.
- `ProviderModelSpec::to_benchlm_profile()` (≈120) skorların yanında fiyatları (1.0/0.15/4.0), Elo'yu (`1380 + 1.5·overall`), tok/s değerini, multimodal/multilingual eksenlerini ve `EvidenceConfidence::Supported` düzeyini de uyduruyor. Router uydurma veriyi "destekli kanıt" olarak görüyor.

### 1.2 Sağlayıcı yoklaması

`probe_all_providers(saved_prefs)` (providers.rs ≈1104) 5 sağlayıcıyı sırayla yoklar. Kurulum ve kimlik doğrulama durumu CLI dosyalarından ve `claude auth status` çıktısından okunur. Her `ProviderProbeReport.models` yukarıdaki fonksiyonlardan doldurulur. API anahtarlarına hiç bakılmaz: `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `OPENAI_BASE_URL`, `GEMINI_API_KEY` yalnızca `mirk-adapters/src/sdk.rs` içindeki `MultiProviderSdkDispatcher` tarafından, istek atılırken kullanılır.

### 1.3 Router'a aktarım

`mirk-server/src/lib.rs::refresh_live_providers_and_router` (≈1005):
1. `probe_all_providers` sonucundan `ready` olan raporların modellerini toplar (`active_models`).
2. Bunları `to_benchlm_profile` ile profile çevirir ve `router.replace_benchlm_catalog(profiles)` çağırır.
3. Bu fonksiyon `GET /api/v1/providers`, `POST /api/v1/providers/probe`, `POST /api/v1/models/sync` ve `GET /api/v1/workflows/default` **isteklerinin her birinde** yeniden çalışır. Canlı HTTP keşfi buraya eklenirse her sayfa yüklemesinde dış API'lere istek gider. Bu yüzden önbellek şart.

`SmartRouter::replace_benchlm_catalog` (`mirk-core/src/router.rs` ≈637) **boş listeyi yok sayıyor**. Tüm sağlayıcıların bağlantısı kesilse bile router eski kataloğu tutmaya devam eder (§4.5).

BenchLM tarafı ayrı tutuluyor: `AppState.benchlm_reference` (gömülü katalog veya `BenchLmSyncClient::load_or_sync` ile `.mirk/benchlm_snapshot.json`). Bu katalog yalnızca arayüzdeki tabloya gönderiliyor; **canlı modellerin skorlanmasında kullanılmıyor.**

### 1.4 Store: `connected_models`

- Şema: `slug, enabled, auth_source, updated_at` (`migrations/001_init_sqlite.sql:70`).
- Migration 1, tablo boşsa **gömülü BenchLM kataloğunun** slug'larıyla doldurur (`auth_source='sdk_or_cli'`).
- `POST /api/v1/models/sync` çağrısı `ensure_catalog_connections_seeded` ile BenchLM slug'larını ekler; ilk 6 kayıt ve açık ağırlıklı ücretsiz modeller varsayılan olarak açık gelir.
- `set_model_connection` / `PUT` bağlantı uç noktası kullanıcının açma/kapama tercihini yazar.
- **Sağlayıcıdan gelen model slug'ları (`claude-opus-4-6`, `codex-gpt-5-4`, `ollama-…`) bu tabloya hiç yazılmıyor.**

### 1.5 Router'ın tüketimi ve gizli hata

`handle_submit_task` ve handoff (`lib.rs` ≈416, ≈3081), `store.enabled_model_slugs()` sonucunu `route_with_connections(..., connected_slugs)` fonksiyonuna verir. Router önce `benchlm_catalog`'u (yani canlı sağlayıcı profillerini) bu kümeyle süzer. Slug'lar BenchLM uzayında, katalog ise sağlayıcı uzayında olduğu için kesişim çoğu zaman **boş** çıkar. Bu durumda router'daki yedek dal (≈742) **tüm kataloğa** döner. Sonuç olarak kullanıcının model açma/kapama ayarı rotalamada fiilen etkisiz. Bu tasarım bu hatayı da kapatır.

### 1.6 Sohbetin yürütülmesi

`execute_provider_chat_turn`, `model.api_model_id` değerini CLI'ye iletir: Claude için `claude -p --model <id>`, Codex ve Gemini için `-m <id>`, Ollama için `/api/chat`. Dolayısıyla keşfedilen kimliğin **o CLI tarafından kabul edilir** olması gerekir. API'den gelen bir kimliğin CLI aboneliğinde (OAuth) çalışacağının garantisi yok (§2.6).

### 1.7 Studio

- `app.js::loadProviders` → `GET /api/v1/providers` → `state.activeModels` (model seçici ve sayaçlar).
- "Refresh live data" düğmesi (`#sync-bench-modal-btn`) → `POST /api/v1/models/sync` (yalnızca BenchLM'yi yeniler) → `loadProviders()`.
- "↻ Verify SDKs & History" → `POST /api/v1/providers/probe`.
- BenchLM tablosu `overall_score` değerini `Number(...)||0` ile gösteriyor; `null` gelirse "0.0" görünür ve düzeltilmesi gerekir.

---

## 2. Sağlayıcı bazında canlı keşif yöntemi

Doğrulama notu: Bu oturumda `docs.anthropic.com`, `ai.google.dev` ve `platform.openai.com` adreslerine ağdan doğrudan erişilemedi. Aşağıdaki maddeler resmi doküman sayfalarının arama sonuçlarındaki içeriğiyle doğrulandı. Doğrulanamayanlar **"doğrulanmadı"** olarak işaretlendi. Uygulamada bu alanlar `#[serde(default)]` ile opsiyonel ayrıştırılmalı.

### 2.1 Anthropic (API anahtarı varsa)
- `GET https://api.anthropic.com/v1/models`. Başlıklar: `x-api-key: <ANTHROPIC_API_KEY>`, `anthropic-version: 2023-06-01`. Bu sürüm, `sdk.rs` ile aynı ve dokümandaki örneklerde geçiyor. **Doğrulandı.**
- Sayfalama: `limit` varsayılanı 20, aralığı 1–1000. `after_id` / `before_id` imleçleri kullanılır; yanıt `data[]`, `has_more`, `first_id`, `last_id` içerir. Sonraki sayfa için `after_id = last_id` verilir. **Doğrulandı.** `limit=1000` kullanılmalı ve `has_more=false` olana dek devam edilmeli (en fazla 10 sayfa).
- Öğe alanları: `id`, `display_name`, `created_at`, `type`. **Doğrulandı.** Bağlam penceresi veya yetenek alanları (`max_input_tokens` vb.) **doğrulanmadı**; varsa opsiyonel okunmalı, yoksa BenchLM eşleşmesinden ya da varsayılan 200K'dan alınmalı.
- Sıralama yeniden eskiye. Yaşam döngüsü filtresi verilmezse etkin ve kullanımdan kalkmakta olan (deprecated) modeller döner. Kullanımdan kalkmakta olanları ayıklayacak alanın adı **doğrulanmadı**; bu alanlar opsiyonel olarak okunur ve `deprecated=true` olanlar varsayılan kapalı gelir.
- Filtre: Tüm `type=="model"` kayıtları sohbete uygundur; ek filtre gerekmez.

### 2.2 OpenAI (API anahtarı varsa)
- `GET {OPENAI_BASE_URL or https://api.openai.com/v1}/models`, `Authorization: Bearer <OPENAI_API_KEY>`. **Doğrulandı.**
- Yanıt: `{object:"list", data:[{id, object:"model", created, owned_by}]}`. Opsiyonel bir `shutdown_date` alanı belgelenmiş. REST tarafında sayfalama parametresi **doğrulanmadı**; tek istek atılır, yine de yanıtta `has_more`/`last_id` varsa izlenir.
- Bağlam penceresi ve yetenek bilgisi **yok**. Hangi modelin sohbet ya da Codex uyumlu olduğu API'den anlaşılamaz, bu yüzden filtre sezgiseldir:
  - Dışla: `embedding`, `tts`, `whisper`, `transcribe`, `dall-e`, `gpt-image`, `image`, `moderation`, `realtime`, `audio`, `search-preview`, `davinci`, `babbage`, `sora`, `computer-use`.
  - Dahil et: `^gpt-`, `^o\d`, `codex`, `^chatgpt-`.
  - Tarihli anlık görüntüler (`-YYYY-MM-DD`) aynı temel ada sahip bir takma ad varsa **varsayılan kapalı** gelir.
- **Codex CLI kapsamı:** API'de listelenen bir modelin ChatGPT girişiyle çalışan Codex CLI'de kullanılabileceği garanti değil. API anahtarıyla keşfedilen modeller `source=api` olarak işaretlenir ve yalnızca API yolu (`MultiProviderSdkDispatcher`) etkinse çalıştırılabilir sayılır (§2.6).

### 2.3 Google Gemini (API anahtarı varsa)
- `GET https://generativelanguage.googleapis.com/v1beta/models?pageSize=1000[&pageToken=…]`. **Doğrulandı.** `pageSize` varsayılanı 50, üst sınırı 1000. `nextPageToken` yoksa son sayfaya gelinmiştir. **Doğrulandı.**
- Kimlik doğrulama: Anahtar **`x-goog-api-key` başlığında** gönderilir, URL'de asla `?key=` kullanılmaz. Referans sayfasındaki `curl` örneği `key` sorgu parametresini kullanıyor. Başlık biçimi Gemini API'nin genel olarak desteklediği ve kodda `generateContent` için zaten kullanılan yöntem; `models.list` sayfasında ayrıca **doğrulanmadı**. Mevcut `sdk.rs` testi (`gemini_api_key_goes_in_header_not_url`) aynı yaklaşımla listeleme için de yazılmalı.
- Model alanları: `name` (`models/gemini-…`), `baseModelId`, `displayName`, `inputTokenLimit`, `outputTokenLimit`, `supportedGenerationMethods`, `thinking`. Bunlar **doğrulandı**.
- Filtre: `supportedGenerationMethods` içinde `generateContent` olmalı. Ek olarak `embedding`, `aqa`, `imagen`, `veo`, `tts`, `-image` içeren adlar dışlanır. Kimlik `name` alanından `models/` öneki atılarak alınır ve `validate_model_id` ile doğrulanır.
- `context_window_tokens = inputTokenLimit`, `supports_effort = thinking == true`.

### 2.4 Ollama
- `GET {OLLAMA_HOST or http://127.0.0.1:11434}/api/tags` → `models[].name`, `model`, `details.{family, parameter_size, quantization_level}`. **Doğrulandı.**
- Bağlam için model başına `POST /api/show` çağrılır, gövde `{"model": "<name>"}`. Bağlam penceresi `model_info["<general.architecture>.context_length"]` alanında, yetenekler `capabilities: ["completion","vision","tools",…]` alanında. **Doğrulandı.**
  - `capabilities` içinde `completion` olmayan modeller (yalnızca embedding olanlar) dışlanır.
  - `/api/show` çağrıları en fazla 4 eşzamanlı yapılır ve `digest` anahtarıyla kalıcı önbelleğe alınır (digest değişmedikçe tekrar sorulmaz).
- Zaman aşımı yerelde 320 ms → 1,5 s'ye çıkarılır (`/api/show` büyük modellerde yavaş olabilir). Yoklama yolu yine kısa kalır, çünkü sonuç önbellekten gelir.

### 2.5 OpenAI uyumlu üçüncü taraf uçlar
- `OPENAI_BASE_URL` (OpenRouter, DeepSeek, Together, LM Studio, vLLM vb.) için de `GET {base}/models` + Bearer kullanılır. Çoğu bu biçimi uygular, ancak alan zenginliği değişir.
- OpenRouter `context_length` ve `pricing` alanları döndürür; varsa opsiyonel okunur. Bu alan adlarının her sağlayıcıda var olduğu **doğrulanmadı**. Okunamazsa sezgisel filtre uygulanmaz (üçüncü taraf adları farklıdır); tüm modeller listelenir ve kullanıcı seçer.
- `base_url` yalnızca `https://` olmalı. İstisna olarak `http://localhost` ve `http://127.0.0.1` kabul edilir. Anahtar başka bir alana sızmasın diye yönlendirmeler **kapatılır** (`redirect::Policy::none()`).

### 2.6 Yalnızca CLI bağlantıları (API anahtarı yok)

| CLI | Canlı liste | Karar |
|---|---|---|
| `claude` (OAuth) | Belgelenmiş bir "list models" komutu **yok**. `/model` etkileşimli seçici açar. `--model` takma adları (`opus`, `sonnet`, `haiku`, `best`) en yeni sürüme çözer. **Doğrulandı.** OAuth belirteciyle `/v1/models` çağrılabileceği **doğrulanmadı**; denenmeyecek. | Yedek liste **takma adlardan** oluşur: `opus`, `sonnet`, `haiku`, ayrıca `settings.json` içindeki `model`. Takma ad CLI'de her zaman geçerli olduğu için eskimez. Arayüzde "Claude Code takma adı · en yeni sürüme çözülür" yazar. `ANTHROPIC_API_KEY` varsa API listesi eklenir ve ayrıca `source=api` olarak etiketlenir. |
| `codex` (ChatGPT girişi) | `~/.codex/models_cache.json`: Codex'in kendi tuttuğu ve açılışta yenilediği önbellek. Şeması **resmi değil**; topluluk raporlarına göre `.models[].slug` ve görünen ad içeriyor. Eski kalabildiği bildirilmiş. | Önce bu dosya toleranslı biçimde ayrıştırılır (bilinmeyen alanlar yok sayılır, hata olursa sessizce yedeğe düşülür). `source=cli_cache`, `stale_after = dosya mtime + 24 sa`. Ardından `config.toml` okunur, bu kez **yalnızca** tam anahtar `model = "…"` ve `[profiles.*].model` dikkate alınır. En son sabit yedek kullanılır. |
| `gemini` (Google OAuth) | Listeleme komutu ya da önbellek dosyası **doğrulanmadı**. | `GEMINI_API_KEY` veya `GOOGLE_API_KEY` varsa §2.3 uygulanır. Yoksa küçük sabit yedek kullanılır (`source=static`, arayüzde "canlı liste alınamadı"). |
| Antigravity | Herkese açık API yok. | Sabit liste korunur (`source=static`). **Skorlar kaldırılır**, BenchLM eşleşmesine bırakılır. |

**Çalıştırılabilirlik kuralı:** Her keşif kaydı `runnable_via: Cli | Api | Both` taşır. Sohbet CLI ile yürütüldüğü için `Api`-yalnız kayıtlar, `MultiProviderSdkDispatcher` sohbet yoluna bağlanana kadar seçicide **görünür ama router için uygun değil** sayılır ("API anahtarı yolu – yakında"). Bu, kullanıcının "tüm modelleri görme" beklentisiyle çalışmayan bir kimliği CLI'ye vermeme güvenliğini dengeler.

---

## 3. Skor sorunu: karar

**Karar: Uydurma skorların hepsi kaldırılır. Skor yalnızca BenchLM eşleşmesinden gelir. Eşleşme yoksa skor `None` olur ve router `Unrated` politikasını uygular.**

### 3.1 Veri modeli
- `ProviderModelSpec`: `overall_score`, `coding_score`, `reasoning_score` → `Option<f64>`. API ve arayüz için `#[serde(default)]` ile geriye uyumlu kalır (`null`).
- Yeni alanlar: `source: ModelSource { Live, CliCache, Static }`, `runnable_via`, `benchlm_match: Option<String>` (eşleşen BenchLM slug'ı), `context_window_tokens: Option<usize>`, `deprecated: bool`.
- `mirk-core::EvidenceConfidence` enum'una **`Unrated`** varyantı eklenir. `uncertainty_sigma()` bu varyant için 12.0, `prior_strength()` 2.0 döner.

### 3.2 BenchLM eşleştirme (`mirk-core::benchlm::match_live_model`)
Normalizasyon `norm(id)` adımları:
1. Küçük harfe çevir.
2. `models/` önekini at.
3. Tarih son ekini at: `-\d{8}`, `-\d{4}-\d{2}-\d{2}`.
4. `-latest`, `-preview`, `-exp(-\d+)?` son eklerini at.
5. `.`, `_`, `:` ve boşluk karakterlerini `-` yap.
6. Ollama için `:tag` kısmını ayır (`qwen2.5-coder:7b` → `qwen2-5-coder` + boyut `7b`).

Eşleşme sırası:
1. `norm(api_id) == benchlm.slug`
2. `norm(api_id) == slugify(benchlm.name)`
3. `norm(display_name) == slugify(benchlm.name)`
4. Takma ad eşlemesi (yalnızca Claude CLI için `opus`/`sonnet`/`haiku` → aynı ailenin `status_current` olan en yüksek sürümü), kanıt düzeyi `Estimated`
5. Bulanık eşleşme yok. Yanlış pozitif, eksik skordan daha zararlı.

Eşleşen modelin profili BenchLM kaydından **kopyalanır**: kategoriler, `interval_90`, fiyat, Elo, tok/s ve kanıt düzeyi. Profilin `slug`, `api_model_id`, `engine_family` ve `context_window_tokens` alanları (canlı veri varsa) canlı keşiften gelir.

### 3.3 Eşleşmeyen modelin profili ve router davranışı
- `overall_score` alanı `BenchLmModelProfile` içinde `f64` olarak kalır; tüm router matematiği bu alana bağlı. Değer **nötr öncül**le doldurulur: aynı sağlayıcının eşleşen modellerinin medyanı − 8 puan; hiç eşleşen yoksa sabit `UNRATED_PRIOR = 60.0`. Kategoriler `None`, `evidence = Unrated`, `interval_90 = None`.
- `compute_benchlm_capability_score` zaten "ölçülmüş eksen yoksa `overall_score` kullan" dalına sahip. `Unrated` için η = 1.0 (CriticalCode modunda 1.5) olur; LCB öncülün yaklaşık 12–18 puan altına iner. Böylece **Auto modu skorlu bir model varken skorsuz modeli seçmez.**
- **Yalnızca skorsuz modeller bağlıysa** (ör. yalnızca Ollama veya Antigravity) router yine bir seçim yapar. Sıralama: (a) `model_outcomes` içindeki gerçek başarı geçmişi (Beta posterior, mevcut mekanizma), (b) bağlam penceresi, (c) sağlayıcının varsayılan modeli (`settings.json`/`config.toml` ya da takma ad), (d) slug'ın alfabetik sırası (deterministik).
- Kullanıcı modeli elle sabitlerse (pinned) skor yokluğu hiçbir şeyi engellemez.
- Fiyat: Eşleşme yoksa fiyat bilinmez. Ollama için 0 alınır; bulut modelleri için `input_price_per_m` sağlayıcıdaki eşleşen modellerin medyanı kullanılır, o da yoksa 3.0/15.0. Fiyat yalnızca bütçe eşiği için kullanılır. `RankedModelCandidate` içine `price_known: bool` eklenir ve arayüzde "≈" ile gösterilir.
- `RoutingDecision` gerekçesinde skorsuz model seçildiyse "BenchLM skoru yok – öncül kullanıldı" notu yer alır.

### 3.4 `to_benchlm_profile` kaldırılır
Yerine `mirk-core` içinde `fn build_routing_profile(spec: &LiveModelSpec, catalog: &[BenchLmModelProfile]) -> BenchLmModelProfile` tanımlanır. Bunun için core'a bridge'den bağımsız bir `LiveModelSpec` tipi gerekir (§6). Elo, tok/s ve multimodal uydurmaları silinir.

---

## 4. Önbellek, sayfalama, zaman aşımı, yedek, temizlik, güvenlik

### 4.1 Önbellek ve TTL
- `AppState` içine `discovery_cache: Arc<tokio::sync::Mutex<HashMap<ProviderId, CachedDiscovery>>>` eklenir.
  - `CachedDiscovery { fetched_at, ok: bool, models, error: Option<String>, credential_fingerprint: u64 }`
  - `credential_fingerprint`: anahtarın SHA-256 özetinin ilk 8 baytı. Anahtar değişirse önbellek geçersizleşir; anahtarın kendisi saklanmaz.
- TTL: başarılıysa **15 dk**, başarısızsa **60 sn**, Ollama için **30 sn** (yerel, ucuz).
- `GET /api/v1/providers` ve diğer pasif çağrılar **yalnızca önbellekten** okur. TTL dolmuşsa eski veriyi hemen döndürür ve arka planda tek bir yenileme başlatır (stale-while-revalidate). Aynı anda tek yenileme olur; bunun için sağlayıcı başına `tokio::sync::Mutex` ya da `OnceCell` kullanılır.
- `POST /api/v1/providers/probe` ve `POST /api/v1/models/sync` (`force=true`) TTL'yi atlar.
- Kalıcılık: Son başarılı liste store'a (`connected_models` + `last_seen_at`) yazılır. Böylece uygulama açılışında ağ olmasa da liste görünür.

### 4.2 Sayfalama
Ortak `paginate` yardımcısı kullanılır. Üst sınırlar: en fazla **10 sayfa** ve en fazla **1000 model**. Sınır aşılırsa uyarı loglanır ve elde edilenle devam edilir. Aynı imleç ikinci kez gelirse döngü kırılır.

### 4.3 Zaman aşımı
- Bulut: `connect_timeout` 3 sn, istek başına 8 sn, sağlayıcı başına toplam bütçe 15 sn.
- Yerel (Ollama): 1,5 sn.
- Sağlayıcılar `futures::join_all` ile **paralel** sorgulanır. Bugün sıralı çalışıyorlar.

### 4.4 Hata ve yedek sırası
`Live (API)` → `CliCache` → **son başarılı liste (store)** → `Static` (takma ad veya sabit yedek).

| Durum | Davranış |
|---|---|
| 401/403 | `DiscoveryError::Unauthorized`. Yedeğe düşülür; arayüzde "API anahtarı geçersiz" uyarısı çıkar. Negatif TTL uygulanır. |
| 429 | `Retry-After` başlığına uyulur (en fazla 60 sn). Son başarılı liste kullanılır. |
| 5xx / ağ hatası / zaman aşımı | Son başarılı liste kullanılır, `stale=true`. |
| Bozuk JSON | `DiscoveryError::Parse`. Önbellek **ezilmez** (BenchLM istemcisindeki "boş veya bozuk iyi önbelleği ezmez" ilkesiyle aynı). |
| 200 ve boş liste | API'den gelmişse geçerli kabul edilir (gerçekten model yok); önceki liste `available=0` yapılır. Codex CLI önbelleğinden boş gelirse geçersiz sayılır ve yedeğe düşülür. |

Rapora `discovery: { source, fetched_at, stale, error_kind }` eklenir.

### 4.5 Bağlantı kesilince veya anahtar silinince temizlik
- Sağlayıcı `ready=false` olursa (CLI çıkışı, toggle kapalı) ya da anahtar ortamdan silinirse (bir sonraki keşifte parmak izi `None` olur), o sağlayıcının `source=api` kayıtları `available=0` yapılır.
- `enabled` tercihi **silinmez**; yeniden bağlanınca kullanıcının seçimi geri gelir.
- Satırlar 30 gün `last_seen_at` görmezse silinir (`prune_stale_models`).
- `SmartRouter::replace_benchlm_catalog`'un "boş listeyi yok say" davranışı **değiştirilir**. Yeni bir `set_connected_catalog(models)` fonksiyonu boş listeyi kabul eder. `route_with_connections` boş katalogta zaten `None` döndürüyor ve arayüz "SDK REQUIRED" durumunu gösteriyor.
- `route_with_connections` içindeki "bağlı kümeyle kesişim boşsa tüm kataloğa dön" yedek dalı **kaldırılır**. Bu dal kapatılmış modellerin rotalanmasına yol açıyordu; artık `None` döner ve arayüz "etkin model yok" der. Önkoşul: slug uzayları birleştirilmiş olmalı (§6, adım 4).
- Mevcut `disconnect` akışı (v0.2.2: içe aktarılmış geçmişi siler) bu temizliği de çağırır.

### 4.6 Hız sınırı
Kullanıcı tetiklemeli yenileme sağlayıcı başına en sık **10 sn'de bir** yapılabilir (sunucu tarafında `last_forced_at`). `/api/v1/models/sync` zaten loopback ve yetki korumasında (`lib.rs` ≈1214); `/providers/probe` için de aynı kontrol sağlanmalı.

### 4.7 Sır sızıntısı
- Anahtarlar yalnızca başlıklarda taşınır: `x-api-key`, `Authorization: Bearer`, `x-goog-api-key`. URL'de asla geçmez.
- Tüm `reqwest` hataları `.without_url()` ile sarılır. Hata gövdesinden en fazla 200 karakter alınır ve `session_importer`'daki sır maskeleme fonksiyonundan geçirilir.
- `tracing` alanlarına başlık ya da istek nesnesi yazılmaz; yalnızca `provider`, `status`, `duration_ms`, `count` loglanır.
- Yönlendirme kapalı (`Policy::none()`). Böylece anahtar başka bir alan adına taşınmaz.
- API'ye dönen `ProviderProbeReport` içinde anahtar ya da parmak izi bulunmaz; yalnızca `has_api_key: bool` döner.
- Uzaktan gelen `id` ve `display_name` değerleri güvenilmezdir. `id` için `validate_model_id` uygulanır (128 karakter, `[A-Za-z0-9._:-]`). Ollama için `/` da izinli olmalı (ör. `hf.co/x/y:tag`); bu yüzden ayrı bir `validate_ollama_name` gerekir ve kimlik CLI argümanı ya da JSON alanı olarak gider, URL yoluna konmaz. `display_name` 96 karaktere kırpılır ve kontrol karakterleri atılır. Arayüzde her yerde `escapeHtml` kullanılır.
- Testte `SECRET-KEY-123` gibi bir anahtar için şu doğrulanır: URL'de, hata metninde ve rapor JSON'unda geçmiyor.

---

## 5. Kullanıcı arayüzü etkisi (Studio, `apps/studio/public/app.js`)

1. **Model seçici ve popover:** Modeller sağlayıcıya göre gruplanır. Her modelin yanında bir rozet bulunur: `Canlı`, `CLI önbelleği`, `Takma ad`, `Sabit liste`, `API yolu`. Skor varsa `92.6`, yoksa "—" gösterilir ve imleç üzerine gelince "BenchLM skoru yok" açıklaması çıkar. `deprecated` ve `available=false` modeller soluk görünür ve "Göster" anahtarının arkasında durur.
2. **Uzun listeler:** OpenAI/OpenRouter 100+ model döndürebilir. Popover'a arama kutusu eklenir. "Önerilenler" (BenchLM eşleşenler ve sağlayıcının varsayılanı) üstte, "Tüm modeller (N)" daraltılabilir bölümde yer alır.
3. **Yenile/Sync akışı:**
   - "↻ Verify SDKs & History" düğmesi `POST /providers/probe` çağırır. Bu artık **model keşfini de zorlar** ve düğmede "Modeller alınıyor…" ara durumu gösterilir.
   - "Refresh live data" düğmesi `POST /models/sync` çağırır. Bu çağrı BenchLM'yi yeniler, ardından keşfi zorlar ve eşleştirmeyi yeniden yapar.
   - Yanıta sağlayıcı başına `{source, count, stale, error_kind}` eklenir. Arayüz bunu "Claude: 12 model (canlı) · Gemini: 3 model (sabit liste – API anahtarı yok)" biçiminde gösterir.
4. **Şirket bağlantıları penceresi:** Her sağlayıcı kartında "Model kaynağı" satırı ve "API anahtarı algılandı/algılanmadı" göstergesi olur. 401 durumunda "Anahtar geçersiz" uyarısı ve Yenile düğmesi çıkar. Anahtar giriş formu bu kapsamın dışında; anahtarlar şimdilik ortam değişkeninden okunur.
5. **BenchLM tablosu:** `overall_score` `null` olabilir; `Number(x)||0` yerine `x == null ? "—" : x.toFixed(1)` kullanılır.
6. **Sabitlenmiş model:** `applyProvidersPayload` zaten listede olmayan sabitlemeyi `auto`'ya çeviriyor. `available=false` durumunda da aynı yapılmalı ve kullanıcıya bir kerelik bildirim gösterilmeli.

---

## 6. Somut uygulama planı

### 6.1 Yeni tipler ve trait (yer: `crates/mirk-bridge/src/model_discovery.rs`, yeni modül)

```rust
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ModelSource { Live, CliCache, Static }

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunnableVia { Cli, Api, Both }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredModel {
    pub api_model_id: String,
    pub display_name: String,
    pub context_window_tokens: Option<usize>,
    pub max_output_tokens: Option<usize>,
    pub supports_thinking: Option<bool>,
    pub deprecated: bool,
    pub source: ModelSource,
    pub runnable_via: RunnableVia,
}

#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    #[error("no credentials")] NoCredentials,
    #[error("unauthorized")] Unauthorized,
    #[error("rate limited")] RateLimited { retry_after: Option<std::time::Duration> },
    #[error("network: {0}")] Network(String),   // without_url + maskelenmiş
    #[error("parse: {0}")] Parse(String),
    #[error("http {0}")] Http(u16),
}

#[async_trait::async_trait] // ya da RPITIT (Rust >= 1.75) ile async fn in trait
pub trait ModelDiscovery: Send + Sync {
    fn provider(&self) -> ProviderId;
    /// Ağ yok, saf: CLI önbelleği / config / takma adlar.
    fn offline_models(&self, home: &Path) -> Vec<DiscoveredModel>;
    /// Canlı uç (anahtar yoksa Err(NoCredentials)).
    async fn discover_live(&self, http: &reqwest::Client) -> Result<Vec<DiscoveredModel>, DiscoveryError>;
}

pub struct AnthropicDiscovery { pub base: String, pub api_key: Option<String> }
pub struct OpenAiDiscovery    { pub base: String, pub api_key: Option<String>, pub first_party: bool }
pub struct GeminiDiscovery    { pub base: String, pub api_key: Option<String> }
pub struct OllamaDiscovery    { pub base: String }
pub struct CodexCliCache;      // ~/.codex/models_cache.json + config.toml
pub struct ClaudeCliAliases;   // opus/sonnet/haiku + settings.json
pub struct AntigravityStatic;

pub struct DiscoveryOutcome {
    pub models: Vec<DiscoveredModel>,
    pub source: ModelSource,
    pub stale: bool,
    pub error: Option<DiscoveryErrorKind>, // serileştirilebilir, mesajsız
    pub fetched_at: chrono::DateTime<chrono::Utc>,
}

pub async fn discover_provider(d: &dyn ModelDiscovery, http: &reqwest::Client, home: &Path,
                               last_good: Option<&[DiscoveredModel]>) -> DiscoveryOutcome;

pub fn discovery_http_client() -> reqwest::Client; // connect 3s, timeout 8s, redirect none, UA "mirk/<ver>"
```

Taban URL'ler (`base`) testlerde sahte sunucuya yönlendirmek için parametre olarak alınır. Anahtarlar her keşif çağrısında ortamdan okunur (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY` + `OPENAI_BASE_URL`, `GEMINI_API_KEY` ya da `GOOGLE_API_KEY`, `OLLAMA_HOST`). Ortamı okuma işi tek bir `fn credentials_from_env() -> ProviderCredentials` fonksiyonunda toplanır.

### 6.2 Dosya dosya değişiklikler

| # | Dosya | Değişiklik |
|---|---|---|
| 1 | `crates/mirk-bridge/src/model_discovery.rs` (yeni) | Yukarıdaki tipler, 7 uygulama, `paginate` yardımcısı, OpenAI ve Gemini filtreleri, `validate_*` fonksiyonları, birim testleri. |
| 2 | `crates/mirk-bridge/src/providers.rs` | `build_*_models` fonksiyonları `*_fallback_models()` olarak yeniden adlandırılır ve skorları silinir. Codex `config.toml` ayrıştırıcısı düzeltilir (yalnızca tam `model` anahtarı). `probe_ollama_models_live` `OllamaDiscovery`'ye taşınır. `ProviderModelSpec` skor alanları `Option` olur; `source`, `runnable_via`, `benchlm_match`, `deprecated` alanları eklenir. `to_benchlm_profile` silinir. `probe_all_providers` imzası `probe_all_providers(saved_prefs, discovered: &HashMap<ProviderId, DiscoveryOutcome>)` olur: yoklama kimlik doğrulamayı yapar, modeller dışarıdan gelir. `ProviderProbeReport` içine `discovery` ve `has_api_key` eklenir. |
| 3 | `crates/mirk-bridge/src/lib.rs` | Yeni modül ve tiplerin dışa aktarımı. |
| 4 | `crates/mirk-core/src/benchlm.rs` | `EvidenceConfidence::Unrated`; `normalize_model_id`; `match_live_model(api_id, display, family, catalog) -> Option<&BenchLmModelProfile>`; `LiveModelSpec` (core'da, bridge bağımsız); `build_routing_profile(spec, catalog, provider_medians)`; `UNRATED_PRIOR` sabiti; `compute_benchlm_capability_score` içinde `Unrated` için η değerleri. |
| 5 | `crates/mirk-core/src/router.rs` | `set_connected_catalog` (boş kabul eder). `route_with_connections` içindeki "kesişim boşsa tüm katalog" yedek dalı kaldırılır. Skorsuz modeller için deterministik eşitlik bozma kuralları (§3.3). Gerekçe alanına skor kaynağı eklenir. `replace_benchlm_catalog` CLI uyumluluğu için kalır ama içeriden yeni fonksiyonu çağırır. |
| 6 | `crates/mirk-store/src/lib.rs` + `migrations/` | `LATEST_SCHEMA_VERSION = 4`. `connected_models` tablosuna `provider_id TEXT NULL, api_model_id TEXT NULL, display_name TEXT NULL, context_window INTEGER NULL, source TEXT NULL, available INTEGER NOT NULL DEFAULT 1, last_seen_at TEXT NULL, benchlm_match TEXT NULL` eklenir (`column_exists` korumalı `ALTER`). Yeni fonksiyonlar: `upsert_discovered_models(provider, &[..]) -> Result<()>` (enabled'a dokunmaz; yeni satır için varsayılan: eşleşen veya önerilen modeller açık, tarihli anlık görüntü ve deprecated modeller kapalı); `mark_provider_models_unavailable(provider)`; `prune_stale_models(older_than)`; `list_discovered_models(provider) -> Vec<..>` (açılışta son başarılı liste). Migration 1'deki BenchLM tohumlaması ve `ensure_catalog_connections_seeded` **router uzayından ayrılır**: `auth_source='benchlm_sync'` satırları ve `provider_id IS NULL` olan satırlar `enabled_model_slugs()` sonucuna katılmaz. Postgres migration dosyasına da eşdeğer değişiklik yapılır. |
| 7 | `crates/mirk-server/src/lib.rs` | `AppState.discovery_cache` ve `refresh_models(state, force) -> HashMap<ProviderId, DiscoveryOutcome>` (paralel, TTL, tekil yenileme). `refresh_live_providers_and_router` önce önbellekten keşfi alır, sonra `probe_all_providers`'ı çağırır, ardından store'a `upsert`/`mark_unavailable` yazar, BenchLM eşleştirmesini yapar ve `router.set_connected_catalog` çağırır. `GET /providers` pasiftir; `POST /providers/probe` ve `POST /models/sync` zorlar. `/models/sync` yanıtına `providers: [{id, source, count, stale, error_kind}]` eklenir. `GET /models` yanıtına `score_source` eklenir. Hız sınırı uygulanır. `mark_limit_hit` içindeki `report.models` döngüsü değişmeden çalışır. |
| 8 | `crates/mirk-cli/src/main.rs` | `overall_score` yazdırma kısmı skorsuz için "—" gösterir. `replace_benchlm_catalog` çağrısı korunur. |
| 9 | `crates/mirk-adapters/src/sdk.rs` | Değişiklik yok. İsteğe bağlı: `validate_model_id` `pub(crate)` yerine `mirk-core`'a taşınıp paylaşılır. |
| 10 | `apps/studio/public/app.js` (+ `styles.css`) | §5'teki rozetler, arama ve gruplama, `null` skor gösterimi, sync durumu metni. |
| 11 | `crates/mirk-bridge/Cargo.toml` | `[dev-dependencies] axum` (zaten çalışma alanında) ve `tokio` (test). Yeni dış crate gerekmez. `async-trait` yerine RPITIT tercih edilir (MSRV kontrol edilmeli). |

### 6.3 Test planı

Sahte HTTP sunucusu: `axum::Router` testte `127.0.0.1:0` portunda ayağa kalkar ve keşif yapılarına `base` olarak verilir. Senaryolar:

| Test | Beklenti |
|---|---|
| Anthropic, 3 sayfa (`has_more` true→true→false, `after_id` zinciri) | Tüm modeller birleşir; ikinci istekte `after_id=<last_id>` gelir; `x-api-key` ve `anthropic-version` başlıkları mevcut. |
| Anthropic, imleç döngüsü (aynı `last_id` iki kez) | Döngü kırılır, hata yok, en fazla 10 sayfa. |
| Gemini, `nextPageToken` ile 2 sayfa | Birleşir; `embedContent`-yalnız model süzülür; `models/` öneki atılır; `inputTokenLimit` bağlam penceresine yazılır. |
| Gemini, anahtar başlıkta | Sunucu `x-goog-api-key` başlığını görür; istek URL'sinde anahtar ve `key=` yok. |
| OpenAI filtresi | `text-embedding-3-large`, `tts-1`, `dall-e-3`, `whisper-1` dışlanır; `gpt-5.4`, `o4-mini`, `gpt-5.3-codex` kalır; tarihli anlık görüntü `enabled=false`. |
| 401 | `Unauthorized`; sonuç son başarılı listeye, o da yoksa yedeğe düşer; `error_kind="unauthorized"`; hata metninde anahtar yok. |
| 429 + `Retry-After: 2` | `RateLimited{2s}`; son başarılı liste `stale=true`. |
| 500 / zaman aşımı (sunucu 10 sn uyur, istemci 300 ms) | `Network`; yedek kullanılır, test hızlı biter. |
| Boş liste (`data: []`) | API: geçerli, 0 model, önceki kayıtlar `available=0`. Codex önbelleği boşsa: yedek. |
| Bozuk JSON | `Parse`; önbellek ve store **ezilmez**. |
| Kötü kimlikler (`../x`, `a?b`, 300 karakter, kontrol karakteri içeren ad) | Kayıt atlanır, diğerleri gelir. |
| Ollama `/api/tags` + `/api/show` | Bağlam `llama.context_length` alanından okunur; `capabilities` içinde `completion` olmayan model dışlanır; `OLLAMA_HOST` dikkate alınır. |
| Codex `config.toml` | `model_reasoning_effort = "high"` satırı model **üretmez**; `model = "gpt-5.4"` üretir. |
| Codex `models_cache.json` bozuk veya bilinmeyen şema | Panik yok, yedek kullanılır. |
| BenchLM eşleştirme | `claude-haiku-4-5-20251001` → `claude-haiku-4-5`; `gemini-2.5-pro` → `gemini-2-5-pro`; `models/gemini-x-preview` → `gemini-x`; eşleşmeyen → `Unrated`. |
| Router: skorlu + skorsuz | Auto skorluyu seçer. Yalnızca skorsuz modeller varsa deterministik seçim yapar. Sabitlenmiş skorsuz model seçilir. |
| Router: tüm modeller kapalı | `None` döner (eski "tüm kataloğa dön" davranışı yok). |
| Router: boş katalog | `set_connected_catalog(vec![])` sonrası `None`. |
| Store migration 3→4 | Eski DB açılır, satırlar korunur, yeni sütunlar NULL/varsayılan; `enabled_model_slugs` yalnızca sağlayıcı satırlarını döndürür. |
| Store: yeniden bağlanma | `mark_unavailable` → yeniden `upsert` sonrası kullanıcının `enabled=false` tercihi korunur. |
| Sunucu: TTL | 15 dk içinde iki `GET /providers` → sahte sunucu tek istek görür; `POST /probe` ikinci isteği tetikler; 10 sn hız sınırı uygulanır. |
| Sızıntı | Rapor JSON'u, `tracing` test yakalayıcısı ve hata metinleri `SECRET-KEY-123` içermez. |

### 6.4 Efor tahmini (tek geliştirici)

| İş | Süre |
|---|---|
| `model_discovery.rs` + 7 uygulama + birim testleri | 2,5 gün |
| Sahte sunucu entegrasyon testleri | 1 gün |
| core: eşleştirme, `Unrated`, router değişiklikleri ve testleri | 1,5 gün |
| store migration v4 ve fonksiyonları (SQLite + Postgres) | 1 gün |
| server: önbellek, TTL, paralellik, uç noktalar | 1 gün |
| Studio arayüzü | 1–1,5 gün |
| Uçtan uca doğrulama ve gözden geçirme | 0,5–1 gün |
| **Toplam** | **≈ 8,5–9,5 iş günü** |

Önerilen PR sırası:
1. Skorların kaldırılması, `Unrated` ve eşleştirme (keşif olmadan da değer üretir).
2. Store v4 ve router'daki bağlı modeller düzeltmesi.
3. Keşif modülü ve sunucu önbelleği.
4. Arayüz.

### 6.5 Riskler

1. **API ve CLI kimlik uyuşmazlığı:** API'de listelenen model CLI aboneliğinde çalışmayabilir. Azaltma: `runnable_via` alanı, CLI yolunda yalnızca `Cli`/`Both` kayıtlar uygun sayılır.
2. **Resmi olmayan Codex önbellek şeması** sürümler arasında değişebilir. Azaltma: toleranslı ayrıştırma ve sessiz yedek; testte bozuk ve bilinmeyen şema senaryoları.
3. **Belirsiz alanlar:** Anthropic bağlam ve kullanımdan kaldırma alanları, OpenAI sayfalaması ve Gemini `models.list` için başlıkla anahtar gönderimi bu oturumda tam doğrulanamadı. Azaltma: opsiyonel ayrıştırma; uygulama öncesinde resmi sayfalar (`platform.claude.com/docs/en/api/models/list`, `developers.openai.com/api/reference/resources/models/methods/list`, `ai.google.dev/api/models`) ağ erişimi olan bir ortamda tekrar kontrol edilmeli.
4. **Liste şişmesi:** OpenRouter gibi uçlarda 300+ model olabilir. Azaltma: 1000 sınırı, arama, varsayılan kapalı kurallar.
5. **Davranış değişikliği:** "Kesişim boşsa tüm kataloğa dön" dalının kaldırılması, slug uzayı birleşmeden yapılırsa sohbeti kırar. Bu yüzden PR-2, PR-1'den sonra ve atomik gelmeli.
6. **Eşzamanlı düzenleme:** Başka ajanlar aynı crate'leri düzenliyor. `ProviderModelSpec` alan değişikliği geniş etki yaratır (server, cli, testler). Azaltma: `#[serde(default)]` ve kısa ömürlü bir dal.
7. **Skorsuz yerel modeller** Auto'da hiç seçilmeyebilir. Bu bilinçli bir tercih; kullanıcı sabitleyerek seçebilir. Ayrıca gerçek kullanım geçmişi (`model_outcomes`) zamanla öncülü düzeltir.

---

## Kaynaklar (doğrulama için kullanılan resmi ve yarı resmi sayfalar)
- Anthropic Models List: https://platform.claude.com/docs/en/api/models/list.md · https://platform.claude.com/docs/en/api/http/models/list
- OpenAI List models: https://developers.openai.com/api/reference/resources/models/methods/list
- Gemini models.list: https://ai.google.dev/api/models · https://ai.google.dev/api/rest/v1beta/models
- Ollama API (`/api/tags`, `/api/show`): https://github.com/ollama/ollama/blob/main/docs/api.md
- Claude Code model yapılandırması (takma adlar, `/model`): https://code.claude.com/docs/en/model-config
- Codex modelleri ve `models_cache.json` (topluluk raporu, resmi şema değil): https://developers.openai.com/codex/models · https://community.openai.com/t/gpt-5-6-luna-missing-from-model-despite-being-directly-callable-stale-codex-app-server-after-model-catalog-update/1399714
