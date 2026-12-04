import { createSignal, For, onCleanup, Show } from 'solid-js';
import { api, errorText, json, type AccountStatus, type Holdings, type Linked } from '../lib/api';
import { Icon } from '../lib/icons';
import { awaitDiscord, holdSession, startOver } from '../lib/owner';
import { noteUsername, username } from '../lib/username';
import { UsernameClaim } from './Username';
import { deviceZone, formatDateTime, LOCAL_ZONE, offsetMinutes, timeZone } from '../lib/timezone';
import { tl, tlf } from '../lib/i18n';

/** Telegram's and Discord's own marks, in their colours, for the cards that connect them. */
export const BRANDS = {
  telegram: { color: '#26A5E4', path: 'M11.944 0A12 12 0 0 0 0 12a12 12 0 0 0 12 12 12 12 0 0 0 12-12A12 12 0 0 0 12 0a12 12 0 0 0-.056 0zm4.962 7.224c.1-.002.321.023.465.14a.506.506 0 0 1 .171.325c.016.093.036.306.02.472-.18 1.898-.962 6.502-1.36 8.627-.168.9-.499 1.201-.82 1.23-.696.065-1.225-.46-1.9-.902-1.056-.693-1.653-1.124-2.678-1.8-1.185-.78-.417-1.21.258-1.91.177-.184 3.247-2.977 3.307-3.23.007-.032.014-.15-.056-.212s-.174-.041-.249-.024c-.106.024-1.793 1.14-5.061 3.345-.48.33-.913.49-1.302.48-.428-.008-1.252-.241-1.865-.44-.752-.245-1.349-.374-1.297-.789.027-.216.325-.437.893-.663 3.498-1.524 5.83-2.529 6.998-3.014 3.332-1.386 4.025-1.627 4.476-1.635z' },
  discord: { color: '#5865F2', path: 'M20.317 4.37a19.791 19.791 0 0 0-4.885-1.515.074.074 0 0 0-.079.037c-.21.375-.444.865-.608 1.25a18.27 18.27 0 0 0-5.487 0 12.64 12.64 0 0 0-.617-1.25.077.077 0 0 0-.079-.037A19.736 19.736 0 0 0 3.677 4.37a.07.07 0 0 0-.032.027C.533 9.046-.32 13.58.099 18.057a.082.082 0 0 0 .031.057 19.9 19.9 0 0 0 5.993 3.03.078.078 0 0 0 .084-.028 14.09 14.09 0 0 0 1.226-1.994.076.076 0 0 0-.041-.106 13.107 13.107 0 0 1-1.872-.892.077.077 0 0 1-.008-.128 10.2 10.2 0 0 0 .372-.292.074.074 0 0 1 .077-.01c3.928 1.793 8.18 1.793 12.062 0a.074.074 0 0 1 .078.01c.12.098.246.198.373.292a.077.077 0 0 1-.006.127 12.299 12.299 0 0 1-1.873.892.077.077 0 0 0-.041.107c.36.698.772 1.362 1.225 1.993a.076.076 0 0 0 .084.028 19.839 19.839 0 0 0 6.002-3.03.077.077 0 0 0 .032-.054c.5-5.177-.838-9.674-3.549-13.66a.061.061 0 0 0-.031-.03zM8.02 15.33c-1.183 0-2.157-1.085-2.157-2.419 0-1.333.956-2.419 2.157-2.419 1.21 0 2.176 1.096 2.157 2.42 0 1.333-.956 2.418-2.157 2.418zm7.975 0c-1.183 0-2.157-1.085-2.157-2.419 0-1.333.955-2.419 2.157-2.419 1.21 0 2.176 1.096 2.157 2.42 0 1.333-.946 2.418-2.157 2.418z' },
};

export function Brand(props: { kind: keyof typeof BRANDS }) {
  return (
    <svg class="notify-logo" width="18" height="18" viewBox="0 0 24 24" fill={BRANDS[props.kind].color} aria-hidden="true">
      <path d={BRANDS[props.kind].path} />
    </svg>
  );
}


/** The clock the reader reads the page in, which their Telegram messages follow. */
export const clock = () => {
  const zone = timeZone() === LOCAL_ZONE ? deviceZone() : timeZone();
  return { zone, offsetMinutes: offsetMinutes(timeZone(), Date.now()) };
};

/**
 * Signing in with Telegram: everything stays keyed by the browser id it was
 * made under, and signing in gives a browser a session of the account that
 * holds it — its own, ended by signing out of it or of every browser. The link is minted before it is
 * needed, so the button is a plain link — one opened after waiting on the
 * server is a popup, and a popup is blocked — and while it is out the sign-in
 * is asked after until the reader says yes in the chat. Settings shows it, and
 * the journal, which is kept for an account, before it opens.
 */
export function AccountCard(props: { onSignedIn?: () => void }) {
  const [status, setStatus] = createSignal<AccountStatus | null>(null);
  const [error, setError] = createSignal<string | null>(null);
  const [invite, setInvite] = createSignal<{ url: string; code: string } | null>(null);
  const [waiting, setWaiting] = createSignal(false);
  const [note, setNote] = createSignal<string | null>(null);

  const mint = async () => {
    try {
      setInvite(await api.signIn(clock()));
    } catch {
      setInvite(null); // The bot may not have answered yet; the card says so.
    }
  };
  const load = async () => {
    try {
      const next = await api.account();
      setStatus(next);
      setError(null);
      if (next.account) noteUsername(next.account.username ?? null);
      if (!next.account && next.telegram && next.bot && !invite()) void mint();
    } catch (e) {
      setError(errorText(e));
    }
  };
  void load();

  const ask = async () => {
    const code = invite()?.code;
    if (!code || !waiting()) return;
    try {
      const got = await api.signedIn(code);
      if (got.state === 'done') {
        setWaiting(false);
        // The account's things load with the session, on the next load.
        holdSession(got.session);
      } else if (got.state === 'gone') {
        setWaiting(false);
        setNote('Not signed in: the link was declined or has expired. Try again.');
        setInvite(null);
        void mint();
      }
    } catch (e) {
      setError(errorText(e));
    }
  };
  const timer = setInterval(() => void ask(), 2_000);
  // A link is good for ten minutes: a fresh one before it lapses.
  const fresh = setInterval(() => {
    if (!waiting() && !status()?.account) void mint();
  }, 8 * 60_000);
  onCleanup(() => {
    clearInterval(timer);
    clearInterval(fresh);
  });

  const [leaving, setLeaving] = createSignal(false);
  const signOut = async () => {
    if (!confirm('Sign out of this browser? Everything stays with your account; this browser starts empty until you sign in again.')) return;
    setLeaving(true);
    // Ended on the server when it can be; dropped here whatever happens.
    await api.signOut().catch(() => undefined);
    startOver();
  };
  const signOutEverywhere = async () => {
    if (!confirm('Sign out of every browser signed in to this account, this one too? Each one has to sign in again.')) return;
    setLeaving(true);
    try {
      await api.signOutEverywhere();
      startOver();
    } catch (e) {
      setLeaving(false);
      setError(errorText(e));
    }
  };

  // ---- Discord's page: signing in, or linking Discord to this account.
  const [discordWait, setDiscordWait] = createSignal<string | null>(null);
  const viaDiscord = async (mode: 'signin' | 'link') => {
    setError(null);
    setNote(null);
    // Opened before the request, while the click still counts, so a popup blocker lets it through.
    const tab = window.open('', '_blank');
    try {
      const { url, state } = await json<{ url: string; state: string }>('/api/discord/link', { method: 'POST', body: { ...clock(), mode } });
      if (tab) {
        tab.opener = null;
        tab.location.href = url;
      } else location.href = url;
      setDiscordWait(state);
      if (mode === 'signin') awaitDiscord(state);
    } catch (e) {
      tab?.close();
      setError(errorText(e));
    }
  };
  const askDiscord = async () => {
    const state = discordWait();
    if (!state) return;
    try {
      const got = await json<Linked>(`/api/discord/collect/${encodeURIComponent(state)}`);
      if (got.state === 'waiting') return;
      setDiscordWait(null);
      landed(got);
    } catch (e) {
      setDiscordWait(null);
      setError(errorText(e));
    }
  };
  const discordTimer = setInterval(() => void askDiscord(), 2_000);
  onCleanup(() => clearInterval(discordTimer));

  // ---- Telegram's bot: linking Telegram to this account.
  const [telegramWait, setTelegramWait] = createSignal<string | null>(null);
  const linkTelegram = async () => {
    setError(null);
    setNote(null);
    const tab = window.open('', '_blank');
    try {
      const { url, code } = await api.signIn(clock(), true);
      if (tab) {
        tab.opener = null;
        tab.location.href = url;
      } else location.href = url;
      setTelegramWait(code);
    } catch (e) {
      tab?.close();
      setError(errorText(e));
    }
  };
  const askTelegram = async () => {
    const code = telegramWait();
    if (!code) return;
    try {
      const got = await api.signedIn(code);
      if (got.state === 'waiting') return;
      setTelegramWait(null);
      landed(got as Linked);
    } catch (e) {
      setTelegramWait(null);
      setError(errorText(e));
    }
  };
  const telegramTimer = setInterval(() => void askTelegram(), 2_000);
  onCleanup(() => clearInterval(telegramTimer));

  /** Where a sign-in or a link ended up. */
  const landed = (got: Linked) => {
    if (got.state === 'done') holdSession(got.session);
    else if (got.state === 'linked') {
      setNote('Linked: it now also opens this account.');
      void load();
    } else if (got.state === 'elsewhere') void openOffer(got.offer);
    else setNote('Nothing changed: the link was declined or has expired. Try again.');
  };

  // ---- Two accounts, one person: which to keep.
  const [offer, setOffer] = createSignal<{ token: string; mine: Holdings; other: Holdings } | null>(null);
  const openOffer = async (token: string) => {
    try {
      const both = await json<{ this: Holdings; other: Holdings }>(`/api/account/merge/${encodeURIComponent(token)}`);
      setOffer({ token, mine: both.this, other: both.other });
    } catch (e) {
      setError(errorText(e));
    }
  };
  const keep = async (which: 'this' | 'other') => {
    const o = offer();
    if (!o) return;
    const what = which === 'this' ? 'this account' : 'the other account';
    if (!confirm(`Keep ${what}? Every way of signing in to both will open it. The other one's drawings, alerts and journal are not moved: they stay stored, unopened.`)) return;
    try {
      const done = await json<{ session: string | null }>(`/api/account/merge/${encodeURIComponent(o.token)}`, { method: 'POST', body: { keep: which, via: o.other.keys[0]?.provider } });
      setOffer(null);
      if (done.session) holdSession(done.session);
      else {
        setNote('Joined: both ways of signing in now open this account.');
        void load();
      }
    } catch (e) {
      setError(errorText(e));
    }
  };

  // ---- Taking a way of signing in off the account.
  const unlink = async (provider: string) => {
    const name = provider === 'discord' ? 'Discord' : 'Telegram';
    const here = status()?.account?.via === provider;
    if (!confirm(`Unlink ${name}? It will no longer open this account; everything stays.${here ? ` This browser signed in with ${name}, so it will be signed out.` : ''} Browsers signed in with ${name} are signed out.`)) return;
    const stop = confirm(`Also stop alerts to this ${name}? Press Cancel to keep receiving them there.`);
    try {
      await json(`/api/account/key/${provider}${stop ? '?alerts=stop' : ''}`, { method: 'DELETE' });
      if (here) startOver(`${name} was unlinked. Sign in again with another way you linked.`);
      else {
        setNote(`${name} unlinked.`);
        void load();
      }
    } catch (e) {
      setError(errorText(e));
    }
  };

  const linked = (provider: string) => status()?.account?.keys?.find((k) => k.provider === provider);
  const providers = () => [
    { id: 'telegram' as const, name: 'Telegram', on: !!status()?.telegram },
    { id: 'discord' as const, name: 'Discord', on: !!status()?.discord },
  ];

  return (
    <>
      <Show when={status()} fallback={<div class="dim">{error() ?? tl('Reading…')}</div>}>
        {(s) => (
          <Show
            when={s().account}
            fallback={
              <div class="set-card">
                <div class="set-account">
                  <span class="avatar out">
                    <Icon name="user" size={18} />
                  </span>
                  <div class="who">
                    <b>{tl('Not signed in')}</b>
                    <span class="dim">{tl('This browser keeps its things under its own id only.')}</span>
                  </div>
                </div>
                <Show when={s().telegram} fallback={<div class="dim">{tl('Signing in with Telegram is not set up on this server.')}</div>}>
                  <div class="set-actions">
                    <Show when={invite()} fallback={<span class="dim">{s().bot ? tl('Making a link…') : tl('The bot has not answered yet.')}</span>}>
                      {(link) => (
                        <a
                          class="btn primary big"
                          href={link().url}
                          target="_blank"
                          rel="noopener"
                          onClick={() => {
                            setNote(null);
                            setWaiting(true);
                          }}
                        >
                          <Icon name="send" size={13} />
                          <span>{tl('Sign in with Telegram')}</span>
                        </a>
                      )}
                    </Show>
                    <Show when={waiting()}>
                      <span class="warn">{tl('Waiting — press “Yes, sign in” in the Telegram chat.')}</span>
                    </Show>
                  </div>
                  <p class="note">
                    {tl('No password and no phone number: the WhaleTape bot asks you to confirm in Telegram, and your alerts then come to that chat. If you already have an account, this browser switches to it; anything made here before signing in stays behind.')}
                  </p>
                </Show>
                <Show when={s().discord}>
                  <div class="set-actions">
                    <button class="btn big discord-btn" onClick={() => void viaDiscord('signin')}>
                      <Brand kind="discord" />
                      <span>{tl('Sign in with Discord')}</span>
                    </button>
                    <Show when={discordWait()}>
                      <span class="warn">{tl('Waiting — say yes on Discord’s page.')}</span>
                    </Show>
                  </div>
                  <p class="note">{tl('Already have an account with Telegram? Sign in with Telegram first, then link Discord to it under Account, so you do not end up with two.')}</p>
                </Show>
              </div>
            }
          >
            {(a) => (
              <div class="set-card">
                <div class="set-account">
                  <span class="avatar">{(a().name ?? '?').replace(/^@/, '').slice(0, 1).toUpperCase()}</span>
                  <div class="who">
                    <b>{a().name ?? tl('Your account')}</b>
                    <span class="dim">
                      {a().via === 'discord' ? tl('Signed in with Discord · since') : tl('Signed in with Telegram · since')} {formatDateTime(a().since).slice(0, 10)}
                    </span>
                  </div>
                  <button class="btn" disabled={leaving()} onClick={() => void signOut()}>
                    {tl('Sign out of this browser')}
                  </button>
                </div>
                <div class="set-keys">
                  <b>{tl('Ways to sign in')}</b>
                  <For each={providers().filter((p) => p.on || linked(p.id))}>
                    {(p) => (
                      <div class="notify-row key-row">
                        <Brand kind={p.id} />
                        <span class="who">
                          {p.name}
                          <Show when={linked(p.id)}>{(k) => <span class="dim"> · {k().name ?? tl('linked')}</span>}</Show>
                        </span>
                        <Show
                          when={linked(p.id)}
                          fallback={
                            <button class="btn" onClick={() => void (p.id === 'discord' ? viaDiscord('link') : linkTelegram())}>
                              {tl('Link')}
                            </button>
                          }
                        >
                          <button class="btn" disabled={(a().keys?.length ?? 1) <= 1} data-tip={(a().keys?.length ?? 1) <= 1 ? 'The only way in: link another first' : undefined} onClick={() => void unlink(p.id)}>
                            {tl('Unlink')}
                          </button>
                        </Show>
                      </div>
                    )}
                  </For>
                  <Show when={discordWait() || telegramWait()}>
                    <span class="warn">{discordWait() ? tl('Waiting — say yes on Discord’s page.') : tl('Waiting — press “Yes, link it” in the Telegram chat.')}</span>
                  </Show>
                  <Show when={offer()}>
                    {(o) => (
                      <div class="merge">
                        <p class="note">{tl('That one already opens another Tradoor Terminal account. Join the two: choose whose things to keep. The other one\'s drawings, alerts and journal are not moved; they stay stored, unopened.')}</p>
                        <div class="merge-pair">
                          <For each={[{ which: 'this' as const, label: 'This account', h: o().mine }, { which: 'other' as const, label: 'The other account', h: o().other }]}>
                            {(side) => (
                              <div class="merge-side">
                                <b>{tl(side.label)}</b>
                                <span class="dim">{side.h.keys.map((k) => (k.provider === 'discord' ? 'Discord' : 'Telegram') + (k.name ? ` · ${k.name}` : '')).join(', ')}</span>
                                <span class="dim">{side.h.since ? `${tl('since')} ${formatDateTime(side.h.since).slice(0, 10)}` : ''}</span>
                                <span>{tlf('{0} drawings · {1} alerts · {2} trades', side.h.drawings, side.h.alerts, side.h.trades)}</span>
                                <button class="btn" onClick={() => void keep(side.which)}>
                                  {tl('Keep this one')}
                                </button>
                              </div>
                            )}
                          </For>
                        </div>
                        <button class="btn" onClick={() => setOffer(null)}>
                          {tl('Not now')}
                        </button>
                      </div>
                    )}
                  </Show>
                </div>
                <div class="set-username">
                  <div class="set-username-head">
                    <b>{tl('Username')}</b>
                    <Show when={username()} fallback={<span class="dim">{tl('not chosen yet')}</span>}>
                      {(u) => (
                        <span class="uname-kept">
                          @{u()} <span class="dim">{tl('· yours for good')}</span>
                        </span>
                      )}
                    </Show>
                  </div>
                  <Show
                    when={username()}
                    fallback={
                      <>
                        <p class="note">
                          {tl('What you go by where others see you, such as the Frost Scripts you share — in place of your Telegram name, so you can stay anonymous. You choose it once: it can never be changed, and stays with this Telegram account.')}
                        </p>
                        <UsernameClaim />
                      </>
                    }
                  >
                    <p class="note">{tl('Shown with the Frost Scripts you share, in place of your Telegram name. It is bound to this Telegram account and cannot be changed.')}</p>
                  </Show>
                </div>
                <div class="set-actions">
                  <span class="dim">
                    {tl('Signed in on')} {a().devices ?? 1} {tl('browser')}{(a().devices ?? 1) === 1 ? '' : 's'}.
                  </span>
                  <button class="btn" disabled={leaving()} onClick={() => void signOutEverywhere()}>
                    {tl('Sign out everywhere')}
                  </button>
                </div>
                <p class="note">
                  {tl('Sign in on any other browser or device to have the same drawings, journal, layout, watchlists and alerts there. Lost a phone? Sign out everywhere here, or send /signout to the bot in Telegram.')}
                </p>
              </div>
            )}
          </Show>
        )}
      </Show>
      <Show when={error()}>{(e) => <div class="warn">▲ {e()}</div>}</Show>
      <Show when={note()}>{(n) => <div class="dim">{n()}</div>}</Show>
    </>
  );
}
