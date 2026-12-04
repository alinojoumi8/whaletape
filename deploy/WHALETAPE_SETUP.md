# WhaleTape — Production Deployment, Telegram Alerts & LLM Setup

This guide covers connecting **LLM API keys**, setting up **Telegram automated confluence & whale alerts**, connecting external **MCP** clients, and deploying **WhaleTape** to a VPS with Docker Compose + nginx + TLS.

---

## 1. Local Dev Quickstart (`.env.dev`)

`./dev-local serve` loads `.env.dev` from the repo root (`.env.dev` is gitignored — never commit secrets).

Add any of the following lines to `.env.dev`:

```bash
# --- Telegram Bot (from @BotFather) ---
TRADOOR_TELEGRAM_TOKEN="123456789:AA..."

# --- Optional LLM API Key (powers Confluence Alert AI reads + in-app AI drawer) ---
# Provider auto-detects from key prefix (sk-ant- -> Anthropic, AIza -> Gemini,
# sk-or- -> OpenRouter, sk- -> OpenAI), or set explicitly:
#   auto | anthropic | openai | openrouter | gemini | ollama
TRADOOR_LLM_PROVIDER="auto"
TRADOOR_LLM_API_KEY="sk-ant-..."
# Optional overrides:
# TRADOOR_LLM_MODEL="claude-sonnet-4-20250514"
# TRADOOR_LLM_BASE_URL="https://openrouter.ai/api/v1"

# Minimum minutes between automated confluence alerts per coin (bypassed on bias flip)
TRADOOR_CONFLUENCE_COOLDOWN_MIN="15"
```

> **Using local Ollama (zero API key)?** Set:
> ```bash
> TRADOOR_LLM_PROVIDER="ollama"
> TRADOOR_LLM_MODEL="llama3.1:8b"
> TRADOOR_LLM_BASE_URL="http://127.0.0.1:11434/v1"
> ```

Restart the local dev service to apply changes:

```bash
systemctl --user restart tradoor-dev.service
```

Verify readiness (no secrets are ever returned):

```bash
curl -s http://127.0.0.1:8082/api/whales/ai/status | jq
```

---

## 2. Connect Telegram Bot (No Public Webhook Needed)

WhaleTape uses Telegram **long polling**, so Telegram alerts work identically on a local workstation and a production VPS with zero inbound port forwarding.

1. Open **@BotFather** in Telegram and run `/newbot`.
2. Copy the bot token (`123456789:AA...`) into `TRADOOR_TELEGRAM_TOKEN` in `.env.dev` (local) or `/var/www/tradoor/.env` (VPS) and restart the server.
3. Open WhaleTape in your browser → **Settings → Telegram** → click **Link Telegram** → press **Start** in the Telegram chat that opens.
4. Open the **Whales** panel:
   - Click the **Filter** icon → set a **Telegram Whale Alert** threshold (e.g. `≥ $250K`) for BTC / ETH / SOL to opt each coin into both **single mega-whale alerts** and **automated multi-pillar Confluence Alerts**.
   - Open the **`AI`** tab in the Whales panel and click **`Test Alert`** to send an immediate `[TEST]` confluence brief (with AI read if an LLM key is set) directly to your Telegram chat.

---

## 3. Connect External LLM Clients via Native MCP (`/api/mcp`)

WhaleTape exposes a strictly **read-only Streamable HTTP MCP JSON-RPC 2.0** server at `/api/mcp` with 6 tools (`get_market_brief`, `scan_confluence`, `list_active_slicers`, `get_whale_levels`, `get_oi_nlns`, `get_recent_whale_events`):

```json
{
  "mcpServers": {
    "tradoor-whales": {
      "type": "http",
      "url": "http://127.0.0.1:8082/api/mcp"
    }
  }
}
```

You can also click **Copy MCP URL** in the Whales panel **`CTX`** drawer.

---

## 4. Production VPS Deployment (Docker Compose + nginx + TLS)

### Prerequisites
- Ubuntu/Debian VPS (2+ vCPU, 4+ GB RAM, Docker + Compose plugin, nginx + `libnginx-mod-http-brotli-static`, Certbot)

### Steps
1. **Prepare `/var/www/tradoor`:**
   ```bash
   sudo mkdir -p /var/www/tradoor
   cp deploy/compose.yml /var/www/tradoor/compose.yml
   cp deploy/env.example /var/www/tradoor/.env
   chmod 600 /var/www/tradoor/.env
   ```
2. **Edit `/var/www/tradoor/.env`:**
   - Generate secrets: `openssl rand -hex 24` for `POSTGRES_PASSWORD`, `openssl rand -hex 32` for `TRADOOR_ADMIN_KEY`.
   - Set `TRADOOR_SITE_URL=https://your-domain.com` (adds clickable chart deep-links in Telegram alerts).
   - Set `TRADOOR_TELEGRAM_TOKEN=...` and optional `TRADOOR_LLM_*` keys.
3. **Build & start containers:**
   ```bash
   docker build -t tradoor:latest .
   cd /var/www/tradoor
   docker compose up -d
   ```
   - `postgres` runs PostgreSQL 18 on the internal Compose network only.
   - `server` applies all SQL migrations automatically on startup and binds `127.0.0.1:8080`.
   - `web` copies the precompressed static frontend (`br` + `gz`) into `/var/www/tradoor/web` for nginx.
4. **Configure nginx + TLS:**
   ```bash
   sudo cp deploy/nginx/tradoor.conf /etc/nginx/sites-available/tradoor
   sudo cp deploy/nginx/security-headers.conf /etc/nginx/snippets/tradoor-security-headers.conf
   sudo cp deploy/nginx/http.conf /etc/nginx/conf.d/tradoor.conf
   sudo sed -i 's/tradoor.example.com/your-domain.com/g' /etc/nginx/sites-available/tradoor
   sudo ln -sf /etc/nginx/sites-available/tradoor /etc/nginx/sites-enabled/tradoor
   sudo nginx -t && sudo systemctl reload nginx
   sudo certbot --nginx -d your-domain.com
   ```
   - `deploy/nginx/tradoor.conf` already includes unbuffered proxy rules for `/api/whales/live` SSE, `/api/relay/ws` WebSockets, and `/api/mcp`.
   - **Security note:** If you are **not** behind Cloudflare, strip or ignore `CF-Connecting-IP` (or restrict port 80/443 to Cloudflare's published IP ranges) so visitors cannot spoof client IPs for rate limiting. On a public host, consider gating `/api/mcp` with Cloudflare Access or IP allowlisting.
5. **Verify production health:**
   ```bash
   curl -fsS https://your-domain.com/api/health
   curl -fsS https://your-domain.com/api/whales/ai/status
   ```
