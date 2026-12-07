# Devsly (`devsly.io`) PHP Backend & MCP Integration Specification for Mirk

> **STATUS: PROPOSAL, NOT IMPLEMENTED.** This is a blueprint for a Devsly-side backend (`/api/v1/mirk/*`) and
> for a Mirk integration that does not exist yet. In Mirk v0.3.x the Devsly MCP client, OAuth 2.1/PKCE flow
> (no callback, token exchange or storage), device-auth login, federated telemetry and the "16-tool" catalog
> are **stubs or unused code**; the app only builds an authorization URL. Claims about "live" tools, tool counts
> and endpoints describe the intended design and were not verified against the running service.

> **Target Platform:** `https://devsly.io` (PHP 8.3+ Backend + MySQL/PostgreSQL + Hosted MCP `https://devsly.io/mcp`)  
> **Integration Goal:** Seamless account linking, live 16-tool MCP orchestration, federated $R_{\text{hist}}(s, c_T)$ skill telemetry, bidirectional AI Stack / Workflow sync, and Mobile Approval Relay.

---

## 1. Existing `devsly.io` Capabilities Consumed Directly by Mirk

Mirk connects natively to Devsly's existing production endpoints without requiring breaking changes:

1. **Streamable HTTP MCP Server (`https://devsly.io/mcp`):**
   - Protocol: JSON-RPC 2.0 (`2025-06-18`), OAuth 2.1 + PKCE.
   - All **16 live Devsly MCP tools** (`skills_search`, `skill_details`, `devsly_kit`, `skill_publish`, `skill_submissions`, `dns_lookup`, `ip_info`, `http_headers`, `webhook_create`, `webhook_requests`, `webhook_list`, `webhook_delete`, `remove_video_watermark`, `watermark_status`, `audit_page_design`, `discover_site_pages`) are indexed locally inside Mirk's vector catalog with their exact MCP safety hints (`readOnlyHint`, `destructiveHint`, `openWorldHint`) and schema token counts $\tau_s$.
2. **REST Developer API (`https://devsly.io/api/v1/...`):**
   - Supports `X-API-Key` and `Authorization: Bearer <token>` with `X-RateLimit-Remaining` budget awareness inside Mirk's Smart Router.

---

## 2. New Recommended `devsly.io` PHP Endpoints (`/api/v1/mirk/*`)

To unlock full cloud synchronization between `mirk` CLI (on headless VPS or Windows/Mac), Mirk Desktop Studio, Devsly AI Stacks (`devsly.io/u/<slug>`), and global skill ranking, add the following lightweight module to the Devsly PHP backend:

### 2.1 CLI Headless Device Auth (`POST /api/v1/mirk/auth/device` & `POST /api/v1/mirk/auth/poll`)

When a developer runs `mirk login` on a remote Ubuntu server (where localhost browser redirects cannot land directly), RFC 8628 Device Flow provides frictionless login:

- **Request:** `POST https://devsly.io/api/v1/mirk/auth/device`
  ```json
  {
    "client_name": "mirk-cli",
    "os": "linux",
    "arch": "x86_64",
    "hostname_hash": "sha256:9f86d081..."
  }
  ```
- **Response (`200 OK`):**
  ```json
  {
    "device_code": "dvs_dev_98a7f6d5...",
    "user_code": "MIRK-4829",
    "verification_uri": "https://devsly.io/connect?code=MIRK-4829",
    "expires_in": 600,
    "interval": 3
  }
  ```
- Once approved on `devsly.io/connect`, `POST /api/v1/mirk/auth/poll` issues a scoped OAuth 2.1 Bearer token (`scopes: ["mcp:read", "mcp:write", "mirk:stacks", "mirk:telemetry"]`).

### 2.2 Federated Skill Telemetry (`POST /api/v1/mirk/telemetry` & `GET /api/v1/mirk/priors`)

Feeds the $R_{\text{hist}}(s, c_T)$ term in Mirk's skill equation:
$$\text{Score}(s, T) = \alpha \cdot \cos(\vec{v}_T, \vec{v}_s) + \beta \cdot R_{\text{hist}}(s, c_T) - \gamma \cdot \frac{\tau_s}{\tau_{\max}}$$

- **Ingest (`POST /api/v1/mirk/telemetry`):** Zero source code or prompts ever leave the user's machine—only anonymized `(skill_slug, task_category, approved, verification_passed, arbiter_score, tokens_saved)` tuples!
  ```json
  {
    "events": [
      {
        "skill_id": "devsly/audit_page_design",
        "task_category": "frontend_ui",
        "user_approved": true,
        "verification_passed": true,
        "arbiter_score": 97.5,
        "schema_tokens": 210
      }
    ]
  }
  ```
- **Global Priors (`GET /api/v1/mirk/priors`):** Returns aggregated Laplace-smoothed $R_{\text{hist}}(s, c_T)$ priors across the Devsly community so newly installed Mirk clients start with warm, high-accuracy skill rankings on day one.

### 2.3 Bidirectional Workflow & AI Stack Sync (`GET/PUT /api/v1/mirk/stacks`)

Connects Devsly AI Stacks (`https://devsly.io/u/<slug>`) directly to Mirk's Workflow Engine:
- Developers curate a stack of `SKILL.md` repos + Mirk Workflow DAGs (`plan -> execute -> audit_page_design -> test -> git_push_approval`) on `devsly.io` or inside Mirk Studio.
- Running `mirk stack pull u/mxyldrm/fullstack-pro` downloads all pinned `SKILL.md` manifests via `devsly_kit`, indexes their vectors locally, and registers the reusable workflow DAG.

---

## 3. Database Schema Addition for Devsly (MySQL 8 / MariaDB)

```sql
CREATE TABLE mirk_skill_telemetry (
    id BIGINT UNSIGNED AUTO_INCREMENT PRIMARY KEY,
    user_id BIGINT UNSIGNED NULL,
    skill_id VARCHAR(190) NOT NULL,
    task_category VARCHAR(64) NOT NULL,
    approved_count INT UNSIGNED NOT NULL DEFAULT 0,
    rejected_count INT UNSIGNED NOT NULL DEFAULT 0,
    pass_count INT UNSIGNED NOT NULL DEFAULT 0,
    fail_count INT UNSIGNED NOT NULL DEFAULT 0,
    ema_arbiter_score DECIMAL(5,2) NOT NULL DEFAULT 95.00,
    updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
    UNIQUE KEY uq_user_skill_cat (user_id, skill_id, task_category),
    KEY idx_global_Lookup (skill_id, task_category)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

CREATE TABLE mirk_workflows (
    id BIGINT UNSIGNED AUTO_INCREMENT PRIMARY KEY,
    user_id BIGINT UNSIGNED NOT NULL,
    slug VARCHAR(120) NOT NULL,
    title VARCHAR(190) NOT NULL,
    is_public TINYINT(1) NOT NULL DEFAULT 0,
    dag_json JSON NOT NULL,
    required_skills_json JSON NOT NULL,
    version INT UNSIGNED NOT NULL DEFAULT 1,
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
    UNIQUE KEY uq_user_workflow_slug (user_id, slug)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;
```

---

## 4. Reference PHP 8.3 Service (`MirkTelemetryService.php`)

```php
<?php

declare(strict_types=1);

namespace Devsly\Mirk;

use PDO;

final readonly class MirkTelemetryService
{
    public function __construct(private PDO $db) {}

    /**
     * Computes Laplace-smoothed R_hist(s, c_T) in (0, 1) blending user history
     * with global community priors when user sample size is small.
     */
    public function getHistoricalRate(int $userId, string $skillId, string $category): float
    {
        $stmt = $this->db->prepare(
            'SELECT
                COALESCE(SUM(CASE WHEN user_id = :uid THEN pass_count ELSE 0 END), 0) AS u_pass,
                COALESCE(SUM(CASE WHEN user_id = :uid THEN fail_count + rejected_count ELSE 0 END), 0) AS u_fail,
                COALESCE(SUM(pass_count), 0) AS g_pass,
                COALESCE(SUM(fail_count + rejected_count), 0) AS g_fail
             FROM mirk_skill_telemetry
             WHERE skill_id = :sid AND task_category = :cat'
        );
        $stmt->execute(['uid' => $userId, 'sid' => $skillId, 'cat' => $category]);
        $row = $stmt->fetch(PDO::FETCH_ASSOC) ?: ['u_pass' => 0, 'u_fail' => 0, 'g_pass' => 0, 'g_fail' => 0];

        $globalPrior = ((float) $row['g_pass'] + 1.0) / ((float) $row['g_pass'] + (float) $row['g_fail'] + 2.0);
        $priorStrength = 4.0;

        $uPass = (float) $row['u_pass'];
        $uTotal = $uPass + (float) $row['u_fail'];

        return ($uPass + $priorStrength * $globalPrior) / ($uTotal + $priorStrength);
    }
}
```
