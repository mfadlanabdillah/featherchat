/* Feather phone client. Plain JavaScript, no framework, no build step. */
(() => {
  'use strict';

  const $ = (sel) => document.querySelector(sel);
  const TOKEN_KEY = 'feather.token';

  const state = {
    token: localStorage.getItem(TOKEN_KEY) || '',
    me: null,
    snap: null,
    selected: null,
    reply: null,
    actionMsg: null,
    picked: new Set(),
    mode: 'signup',
    search: '',
    lastTyping: 0,
    lastKey: '',
    polling: false,
    busy: false,
    found: [],
    invite: '',
    results: null,
    seen: {},
    attachment: null,
    installEvent: null,
    lastReadSent: {},
  };

  const el = {
    auth: $('#auth'), main: $('#main'), chatView: $('#chatView'),
    authTabs: $('#authTabs'), authForm: $('#authForm'), authName: $('#authName'),
    authPin: $('#authPin'), authError: $('#authError'), authSubmit: $('#authSubmit'),
    chatList: $('#chatList'), emptyList: $('#emptyList'), search: $('#search'),
    hubLine: $('#hubLine'), profileBtn: $('#profileBtn'), newChat: $('#newChat'),
    conn: $('#conn'), connText: $('#connText'),
    back: $('#back'), chatAvatar: $('#chatAvatar'), chatName: $('#chatName'),
    chatSub: $('#chatSub'), messages: $('#messages'), draft: $('#draft'),
    sendBtn: $('#sendBtn'), replyBar: $('#replyBar'), replyName: $('#replyName'),
    replyBody: $('#replyBody'), replyClose: $('#replyClose'), emojiBtn: $('#emojiBtn'),
    scrim: $('#scrim'), newSheet: $('#newSheet'), peopleList: $('#peopleList'),
    groupNameWrap: $('#groupNameWrap'), groupName: $('#groupName'), startChat: $('#startChat'),
    profileSheet: $('#profileSheet'), profileAvatar: $('#profileAvatar'),
    profileName: $('#profileName'), profileSpace: $('#profileSpace'),
    installBtn: $('#installBtn'), signOut: $('#signOut'),
    msgSheet: $('#msgSheet'), reactionRow: $('#reactionRow'),
    replyAction: $('#replyAction'), copyAction: $('#copyAction'), toast: $('#toast'),
    chatInfo: $('#chatInfo'),
    findForm: $('#findForm'), findName: $('#findName'),
    deleteAccount: $('#deleteAccount'), deleteAction: $('#deleteAction'),
    notifyBtn: $('#notifyBtn'),
    attachBtn: $('#attachBtn'), fileInput: $('#fileInput'),
    attachBar: $('#attachBar'), attachName: $('#attachName'), attachClear: $('#attachClear'),
  };

  const EMOJIS = ['👍', '❤️', '😂', '😮', '🙏', '🔥'];

  function esc(value) {
    return String(value == null ? '' : value)
      .replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;').replace(/'/g, '&#39;');
  }

  function colorOf(n) {
    const v = Number(n) || 0x347868;
    return '#' + v.toString(16).padStart(6, '0').slice(-6);
  }

  function initials(name) {
    const bits = String(name || '?').trim().split(/\s+/).filter(Boolean);
    if (!bits.length) return '?';
    return (bits[0][0] + (bits[1] ? bits[1][0] : '')).toUpperCase();
  }

  function toast(text) {
    el.toast.textContent = text;
    el.toast.classList.add('show');
    clearTimeout(toast._t);
    toast._t = setTimeout(() => el.toast.classList.remove('show'), 2300);
  }

  async function api(path, options = {}) {
    const headers = { 'Content-Type': 'application/json' };
    if (state.token) headers.Authorization = 'Bearer ' + state.token;
    let res;
    try {
      res = await fetch(path, { ...options, headers });
    } catch (err) {
      console.error('Feather request failed', path, err);
      const e = new Error('Offline. Check the Wi-Fi and try again.');
      e.offline = true;
      throw e;
    }
    if (res.status === 204) return {};
    let data = {};
    try { data = await res.json(); } catch (err) { /* empty body */ }
    if (!res.ok) {
      const e = new Error(data.error || 'Something went wrong.');
      e.status = res.status;
      throw e;
    }
    return data;
  }

  // ---------------------------------------------------------------- auth
  function setAuthMode(mode) {
    state.mode = mode;
    document.querySelectorAll('#authTabs .seg').forEach((b) => {
      b.classList.toggle('active', b.dataset.mode === mode);
    });
    el.authSubmit.textContent = mode === 'signup' ? 'Create my account' : 'Sign in';
    el.authError.textContent = '';
  }

  el.authTabs.addEventListener('click', (e) => {
    const btn = e.target.closest('.seg');
    if (btn) setAuthMode(btn.dataset.mode);
  });

  el.authForm.addEventListener('submit', async (e) => {
    e.preventDefault();
    const name = el.authName.value.trim();
    const pin = el.authPin.value.trim();
    if (name.length < 2) { el.authError.textContent = 'Pick a name with at least 2 letters.'; return; }
    if (pin.length < 6) { el.authError.textContent = 'Your PIN needs at least 6 characters.'; return; }
    el.authSubmit.disabled = true;
    el.authError.textContent = '';
    try {
      const path = state.mode === 'signup' ? '/api/signup' : '/api/login';
      const payload = { name, pin };
      if (state.mode === 'signup' && state.invite) payload.invite = state.invite;
      const data = await api(path, { method: 'POST', body: JSON.stringify(payload) });
      state.token = data.token;
      state.me = data.me;
      localStorage.setItem(TOKEN_KEY, data.token);
      el.authPin.value = '';
      await enterApp();
    } catch (err) {
      el.authError.textContent = err.message;
    } finally {
      el.authSubmit.disabled = false;
    }
  });

  async function enterApp() {
    await refresh(true);
    if (!state.token || !state.snap) return;
    el.auth.classList.add('hidden');
    el.chatView.classList.add('hidden');
    el.main.classList.remove('hidden');
    renderList();
    startPolling();
    if ('Notification' in window && Notification.permission === 'granted') {
      enablePush().catch(() => {});
    }
  }

  function showAuth(message) {
    stopPolling();
    el.main.classList.add('hidden');
    el.chatView.classList.add('hidden');
    el.auth.classList.remove('hidden');
    if (message) el.authError.textContent = message;
  }

  function signOut() {
    if (state.token) {
      const headers = { Authorization: 'Bearer ' + state.token };
      fetch('/api/logout', { method: 'POST', headers, keepalive: true }).catch(() => {});
      disablePush();
    }
    localStorage.removeItem(TOKEN_KEY);
    state.token = '';
    state.me = null;
    state.snap = null;
    state.selected = null;
    state.found = [];
    state.seen = {};
    if (navigator.clearAppBadge) navigator.clearAppBadge().catch(() => {});
    stopPolling();
    showAuth('');
    history.replaceState(null, '', location.pathname);
  }

  // ---------------------------------------------------------------- data
  function applySnapshot(snap, initial = false) {
    if (!snap || !snap.convs) return;
    state.snap = snap;
    if (snap.me) state.me = snap.me;
    hideConn();
    renderList();
    if (state.selected) {
      const conv = findConv(state.selected);
      if (!conv) {
        closeChat();
      } else {
        renderChatHeader(conv);
        renderMessages(conv, false);
        if (conv.unread > 0) markRead(conv);
      }
    }
    if (initial) {
      el.hubLine.textContent = (location.host || 'your space') + ' · your space';
      updateProfile();
    }
    notifyNew(snap, initial);
  }

  function updateBadge() {
    if (!state.snap || !navigator.setAppBadge) return;
    const unread = state.snap.convs.reduce((sum, c) => sum + (c.unread || 0), 0);
    navigator.setAppBadge(unread).catch(() => {});
  }

  // Web notifications for the tab that is open but hidden. Delivery while the
  // page is closed would need a service-worker push subscription; that is
  // listed in docs/ROADMAP.md as the next step.
  function notifyNew(snap, initial) {
    const fresh = [];
    for (const conv of snap.convs) {
      const messages = conv.messages || [];
      const previous = state.seen[conv.id] || 0;
      const list = messages.filter((m) => m.id > previous && (!state.me || m.from !== state.me.id));
      if (messages.length) {
        state.seen[conv.id] = Math.max(previous, messages[messages.length - 1].id);
      }
      if (!initial && list.length) {
        fresh.push({ conv, message: list[list.length - 1], count: list.length });
      }
    }
    updateBadge();
    if (initial || !document.hidden) return;
    if (!('Notification' in window) || Notification.permission !== 'granted') return;
    for (const item of fresh.slice(0, 3)) {
      const note = new Notification(item.conv.title || item.message.from_name || 'Feather', {
        body: item.count > 1 ? item.count + ' new messages' : item.message.text || 'New message',
        tag: 'feather-' + item.conv.id,
      });
      note.onclick = () => {
        window.focus();
        openChat(item.conv.id);
        note.close();
      };
    }
  }

  async function refresh(initial = false) {
    if (state.busy || !state.token) return;
    state.busy = true;
    try {
      applySnapshot(await api('/api/state'), initial);
    } catch (err) {
      if (err.status === 401) {
        signOut();
        showAuth('Please sign in again.');
      } else if (!initial) {
        showConn(err.offline ? 'Offline — retrying…' : 'Reconnecting…');
      } else {
        throw err;
      }
    } finally {
      state.busy = false;
    }
  }

  function sleep(ms) {
    return new Promise((resolve) => setTimeout(resolve, ms));
  }

  // --------------------------------------------------------------- web push
  function urlB64ToBytes(value) {
    const padded = value.replace(/-/g, '+').replace(/_/g, '/') + '='.repeat((4 - (value.length % 4)) % 4);
    const raw = atob(padded);
    return Uint8Array.from(raw, (c) => c.charCodeAt(0));
  }

  function bytesToB64Url(buffer) {
    const bytes = new Uint8Array(buffer);
    let text = '';
    for (const byte of bytes) text += String.fromCharCode(byte);
    return btoa(text).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
  }

  async function enablePush() {
    if (!state.token) return false;
    if (!('serviceWorker' in navigator) || !('PushManager' in window)) return false;
    const registration = await navigator.serviceWorker.ready;
    const key = (await api('/api/push/key')).key;
    let subscription = await registration.pushManager.getSubscription();
    if (!subscription) {
      subscription = await registration.pushManager.subscribe({
        userVisibleOnly: true,
        applicationServerKey: urlB64ToBytes(key),
      });
    }
    await api('/api/push/subscribe', {
      method: 'POST',
      body: JSON.stringify({
        endpoint: subscription.endpoint,
        p256dh: bytesToB64Url(subscription.getKey('p256dh')),
        auth: bytesToB64Url(subscription.getKey('auth')),
      }),
    });
    return true;
  }

  async function disablePush() {
    if (!('serviceWorker' in navigator) || !('PushManager' in window)) return;
    try {
      const registration = await navigator.serviceWorker.ready;
      const subscription = await registration.pushManager.getSubscription();
      if (!subscription) return;
      await api('/api/push/unsubscribe', {
        method: 'POST',
        body: JSON.stringify({ endpoint: subscription.endpoint }),
      }).catch(() => {});
      await subscription.unsubscribe().catch(() => {});
    } catch (err) { /* no subscription */ }
  }

  // Long poll: the hub answers the moment something changes, so a message
  // arrives without waiting for a timer. A quiet client costs one request
  // every 25 seconds.
  async function startPolling() {
    if (state.polling) return;
    state.polling = true;
    while (state.polling && state.token) {
      try {
        const snap = await api('/api/wait?rev=' + (state.snap ? state.snap.rev : 0));
        if (snap && snap.convs) applySnapshot(snap);
        else await refresh();
      } catch (err) {
        if (err.status === 401) {
          signOut();
          showAuth('Please sign in again.');
          return;
        }
        showConn(err.offline ? 'Offline — retrying…' : 'Reconnecting…');
        await sleep(2500);
      }
      if (document.hidden) await sleep(1000);
    }
    state.polling = false;
  }

  function stopPolling() {
    state.polling = false;
  }

  function showConn(text) {
    el.conn.classList.remove('hidden');
    el.connText.textContent = text;
  }
  function hideConn() { el.conn.classList.add('hidden'); }

  function findConv(id) {
    if (!state.snap) return null;
    return state.snap.convs.find((c) => c.id === Number(id)) || null;
  }
  function findPerson(id) {
    if (!state.snap) return null;
    return (state.snap.people || []).find((p) => p.id === id) || null;
  }

  // ---------------------------------------------------------------- list
  function convPreview(conv) {
    const msgs = conv.messages || [];
    if (!msgs.length) return 'Say hello';
    const last = msgs[msgs.length - 1];
    const mine = state.me && last.from === state.me.id;
    let prefix = '';
    if (mine) prefix = 'You: ';
    else if (conv.group) prefix = (last.from_name || 'Someone') + ': ';
    let text = last.text.replace(/\s+/g, ' ');
    if (!text && last.blob) {
      const mime = last.blob.mime || '';
      text = mime.startsWith('image/') ? '[photo]' : mime.startsWith('audio/') ? '[voice note]' : '[video]';
    }
    return prefix + text;
  }

  function clock(d) {
    return String(d.getHours()).padStart(2, '0') + ':' + String(d.getMinutes()).padStart(2, '0');
  }

  function listTime(sec) {
    if (!sec) return '';
    const d = new Date(sec * 1000);
    const now = new Date();
    if (sameDay(d, now)) return clock(d);
    const y = new Date(now); y.setDate(now.getDate() - 1);
    if (sameDay(d, y)) return 'Yesterday';
    const diff = (now - d) / 86400000;
    if (diff < 7) return d.toLocaleDateString([], { weekday: 'short' });
    return d.toLocaleDateString([], { day: 'numeric', month: 'short' });
  }

  function sameDay(a, b) {
    return a.getFullYear() === b.getFullYear() && a.getMonth() === b.getMonth() && a.getDate() === b.getDate();
  }

  function renderList() {
    if (!state.snap) return;
    const q = state.search.trim().toLowerCase();
    if (q.length >= 2 && state.results) {
      el.chatList.innerHTML = state.results.map((r) => `
        <button class="chat-row" data-id="${r.conv}">
          <span class="avatar" style="background:${colorOf(0x347868)}">${esc(initials(r.title))}</span>
          <span class="chat-main">
            <span class="chat-line1">
              <span class="chat-name">${esc(r.title)}</span>
              <span class="chat-time">${esc(listTime(r.at))}</span>
            </span>
            <span class="chat-preview"><p>${esc(r.from_name)}: ${esc(r.text)}</p></span>
          </span>
        </button>`).join('');
      el.emptyList.classList.toggle('hidden', state.results.length > 0);
      return;
    }
    const convs = state.snap.convs.filter((c) => {
      if (!q) return true;
      if (c.title.toLowerCase().includes(q)) return true;
      return (c.messages || []).some((m) => m.text.toLowerCase().includes(q));
    });

    el.chatList.innerHTML = convs.map((c) => {
      const last = (c.messages || [])[c.messages.length - 1];
      const mine = last && state.me && last.from === state.me.id;
      const tick = mine
        ? (last.read ? '<span class="tick">✓✓</span>' : '<span class="tick single">✓</span>')
        : '';
      const typing = (c.typing || []).length
        ? '<span class="chat-dot"></span><p>typing…</p>'
        : `<p>${esc(convPreview(c))}</p>`;
      const avatarColor = c.group
        ? 0x18a06e
        : (c.members.find((m) => !state.me || m.id !== state.me.id) || {}).color;
      return `
        <button class="chat-row" data-id="${c.id}">
          <span class="avatar" style="background:${colorOf(avatarColor)}">${esc(initials(c.title))}</span>
          <span class="chat-main">
            <span class="chat-line1">
              <span class="chat-name">${esc(c.title)}</span>
              <span class="chat-time">${esc(listTime(c.last_at))}</span>
            </span>
            <span class="chat-preview">
              ${typing}
              ${tick}
              ${c.unread > 0 ? `<span class="badge">${c.unread > 99 ? '99+' : c.unread}</span>` : ''}
            </span>
          </span>
        </button>`;
    }).join('');

    el.emptyList.classList.toggle('hidden', convs.length > 0 || !!q);
    if (!convs.length && q) {
      el.emptyList.querySelector('h2').textContent = 'Nothing found';
      el.emptyList.querySelector('p').textContent = 'Try another name or word.';
      el.emptyList.classList.remove('hidden');
    } else {
      el.emptyList.querySelector('h2').textContent = 'No chats yet';
      el.emptyList.querySelector('p').textContent = 'Start a conversation with someone in this space.';
    }
  }

  el.chatList.addEventListener('click', (e) => {
    const row = e.target.closest('.chat-row');
    if (row) openChat(Number(row.dataset.id));
  });

  let searchTimer = 0;
  el.search.addEventListener('input', () => {
    state.search = el.search.value;
    const q = state.search.trim();
    clearTimeout(searchTimer);
    if (q.length < 2) {
      state.results = null;
      renderList();
      return;
    }
    searchTimer = setTimeout(async () => {
      try {
        const data = await api('/api/search?q=' + encodeURIComponent(q));
        state.results = data.results || [];
      } catch (err) {
        state.results = [];
      }
      renderList();
    }, 300);
    renderList();
  });

  // ---------------------------------------------------------------- chat
  function openChat(id) {
    const conv = findConv(id);
    if (!conv) return;
    state.selected = conv.id;
    state.reply = null;
    state.lastKey = '';
    el.main.classList.add('hidden');
    el.chatView.classList.remove('hidden');
    el.replyBar.classList.add('hidden');
    renderChatHeader(conv);
    renderMessages(conv, true);
    markRead(conv);
    updateHash(conv.id);
  }

  function closeChat() {
    state.selected = null;
    state.reply = null;
    state.attachment = null;
    el.attachBar.classList.add('hidden');
    el.chatView.classList.add('hidden');
    el.main.classList.remove('hidden');
    updateHash(null);
    renderList();
  }

  function updateHash(id) {
    const target = id ? '#chat-' + id : location.pathname;
    if (location.hash !== (id ? '#chat-' + id : '')) {
      history.pushState({ chat: id }, '', target);
    }
  }

  el.back.addEventListener('click', () => {
    if (history.state && history.state.chat) history.back();
    else closeChat();
  });

  window.addEventListener('popstate', (e) => {
    const id = e.state && e.state.chat;
    if (id) {
      const conv = findConv(id);
      if (conv) {
        state.selected = conv.id;
        el.main.classList.add('hidden');
        el.chatView.classList.remove('hidden');
        state.lastKey = '';
        renderChatHeader(conv);
        renderMessages(conv, true);
        markRead(conv);
      }
    } else {
      state.selected = null;
      el.chatView.classList.add('hidden');
      el.main.classList.remove('hidden');
      renderList();
    }
  });

  el.chatInfo.addEventListener('click', () => {
    const conv = findConv(state.selected);
    if (!conv) return;
    const names = conv.members.map((m) => m.name + (state.me && m.id === state.me.id ? ' (you)' : '')).join(', ');
    toast(names);
  });

  function renderChatHeader(conv) {
    el.chatName.textContent = conv.title;
    const other = conv.members.find((m) => !state.me || m.id !== state.me.id) || conv.members[0] || {};
    el.chatAvatar.textContent = initials(conv.title);
    el.chatAvatar.style.background = colorOf(conv.group ? 0x18a06e : other.color);
    const typing = (conv.typing || []);
    if (typing.length) {
      el.chatSub.textContent = typing.length === 1 ? typing[0] + ' is typing…' : 'Several people are typing…';
      el.chatSub.classList.add('typing');
    } else {
      el.chatSub.classList.remove('typing');
      if (conv.group) {
        const online = conv.members.filter((m) => m.online && (!state.me || m.id !== state.me.id)).length;
        el.chatSub.textContent = conv.members.length + ' members' + (online ? ' · ' + online + ' online' : '');
      } else {
        el.chatSub.textContent = other.online ? 'online' : 'in this space';
      }
    }
  }

  function dayLabel(sec) {
    const d = new Date(sec * 1000);
    const now = new Date();
    if (sameDay(d, now)) return 'Today';
    const y = new Date(now); y.setDate(now.getDate() - 1);
    if (sameDay(d, y)) return 'Yesterday';
    return d.toLocaleDateString([], { weekday: 'long', day: 'numeric', month: 'short' });
  }

  function renderMessages(conv, force) {
    const list = conv.messages || [];
    const last = list[list.length - 1];
    const reactionCount = list.reduce((n, m) => n + (m.reactions || []).length, 0);
    const key = conv.id + ':' + list.length + ':' + (last ? last.id : 0) + ':' + reactionCount;
    if (!force && key === state.lastKey) return;
    state.lastKey = key;

    const nearBottom = el.messages.scrollHeight - el.messages.scrollTop - el.messages.clientHeight < 140;
    const firstId = list.length ? list[0].id : 0;
    let html = conv.has_more
      ? `<button id="loadEarlier" class="load-earlier" data-before="${firstId}">Load earlier messages</button>`
      : '';
    let lastDay = '';
    let lastSender = '';
    for (const m of list) {
      const day = dayLabel(m.at);
      if (day !== lastDay) {
        html += `<div class="day"><span>${esc(day)}</span></div>`;
        lastDay = day;
        lastSender = '';
      }
      const mine = state.me && m.from === state.me.id;
      const showSender = conv.group && !mine && lastSender !== m.from;
      lastSender = m.from;

      const quote = m.reply_to
        ? `<div class="quote"><strong>${esc(m.reply_name || 'Reply')}</strong><span>${esc(m.reply_text || '')}</span></div>`
        : '';
      const groups = {};
      (m.reactions || []).forEach((r) => {
        groups[r.emoji] = groups[r.emoji] || { count: 0, mine: false };
        groups[r.emoji].count += 1;
        if (state.me && r.user === state.me.id) groups[r.emoji].mine = true;
      });
      const reactions = Object.keys(groups).length
        ? `<div class="reactions">${Object.entries(groups).map(([emoji, g]) => `<span class="reaction${g.mine ? ' mine' : ''}">${esc(emoji)}${g.count > 1 ? ' ' + g.count : ''}</span>`).join('')}</div>`
        : '';
      const ticks = mine
        ? `<span class="tick${m.read ? '' : ' single'}">${m.read ? '✓✓' : '✓'}</span>`
        : '';
      let media = '';
      if (m.blob && m.blob.url) {
        const mime = m.blob.mime || '';
        const label = esc(m.blob.name || 'attachment');
        if (mime.startsWith('image/')) {
          const src = m.blob.thumb_url || m.blob.url;
          media = `<a href="${esc(m.blob.url)}" target="_blank" rel="noopener"><img class="media" src="${esc(src)}" alt="${label}" loading="lazy"></a>`;
        } else if (mime.startsWith('audio/')) {
          media = `<audio class="media" controls preload="metadata" src="${esc(m.blob.url)}"></audio>`;
        } else if (mime.startsWith('video/')) {
          media = `<video class="media" controls preload="metadata" src="${esc(m.blob.url)}"></video>`;
        }
      }

      html += `
        <div class="msg-row ${mine ? 'out' : 'in'}">
          <div class="bubble" data-id="${m.id}">
            ${showSender ? `<p class="sender" style="color:${colorOf((findPerson(m.from) || {}).color)}">${esc(m.from_name)}</p>` : ''}
            ${quote}
            ${media}
            ${m.text ? `<div class="text">${esc(m.text)}</div>` : ''}
            ${reactions}
            <div class="meta"><span class="time">${esc(clock(new Date(m.at * 1000)))}</span>${ticks}</div>
          </div>
        </div>`;
    }
    el.messages.innerHTML = html;
    if (force || nearBottom) el.messages.scrollTop = el.messages.scrollHeight;
  }

  async function markRead(conv) {
    if (!conv || !state.me) return;
    const list = conv.messages || [];
    const latest = list.length ? list[list.length - 1].id : 0;
    if (!latest || latest <= (state.lastReadSent[conv.id] || 0)) return;
    state.lastReadSent[conv.id] = latest;
    try {
      await api('/api/read', { method: 'POST', body: JSON.stringify({ conv: conv.id }) });
    } catch (err) { /* the next poll retries */ }
  }

  // ---------------------------------------------------------------- compose
  function autoGrow() {
    el.draft.style.height = 'auto';
    el.draft.style.height = Math.min(el.draft.scrollHeight, 120) + 'px';
  }

  el.draft.addEventListener('input', () => {
    autoGrow();
    const conv = findConv(state.selected);
    const text = el.draft.value.trim();
    if (!conv || !text) return;
    const now = Date.now();
    if (now - state.lastTyping > 1600) {
      state.lastTyping = now;
      api('/api/typing', { method: 'POST', body: JSON.stringify({ conv: conv.id }) }).catch(() => {});
    }
  });

  el.draft.addEventListener('keydown', (e) => {
    if (e.key === 'Enter' && !e.shiftKey && !e.isComposing) {
      e.preventDefault();
      sendMessage();
    }
  });

  el.sendBtn.addEventListener('click', sendMessage);

  el.attachBtn.addEventListener('click', () => el.fileInput.click());
  el.attachClear.addEventListener('click', () => {
    state.attachment = null;
    el.attachBar.classList.add('hidden');
  });
  async function uploadBytes(blob, mime, name) {
    const res = await fetch(
      '/api/upload?mime=' + encodeURIComponent(mime) + '&name=' + encodeURIComponent(name),
      {
        method: 'POST',
        headers: { Authorization: 'Bearer ' + state.token, 'Content-Type': 'application/octet-stream' },
        body: blob,
      }
    );
    const data = await res.json().catch(() => ({}));
    if (!res.ok) throw new Error(data.error || 'Upload failed');
    return data.blob;
  }

  async function makeThumb(file) {
    if (!file.type.startsWith('image/')) return null;
    try {
      const bitmap = await createImageBitmap(file);
      const scale = Math.min(1, 480 / Math.max(bitmap.width, bitmap.height));
      const canvas = document.createElement('canvas');
      canvas.width = Math.max(1, Math.round(bitmap.width * scale));
      canvas.height = Math.max(1, Math.round(bitmap.height * scale));
      canvas.getContext('2d').drawImage(bitmap, 0, 0, canvas.width, canvas.height);
      return await new Promise((resolve) => canvas.toBlob(resolve, 'image/jpeg', 0.72));
    } catch (err) {
      return null;
    }
  }

  el.fileInput.addEventListener('change', async () => {
    const file = el.fileInput.files && el.fileInput.files[0];
    el.fileInput.value = '';
    if (!file) return;
    if (file.size > 4 * 1024 * 1024) { toast('Files must be 4 MB or smaller'); return; }
    const mime = file.type || '';
    if (!/^(image|audio|video)\//.test(mime)) { toast('Photos, voice notes and video only'); return; }
    toast('Uploading…');
    try {
      const uploaded = await uploadBytes(file, mime, file.name || 'file');
      const thumbFile = await makeThumb(file);
      if (thumbFile) {
        try {
          uploaded.thumb = await uploadBytes(thumbFile, 'image/jpeg', 'thumb.jpg');
        } catch (err) { /* a thumbnail is optional */ }
      }
      state.attachment = uploaded;
      el.attachName.textContent =
        (uploaded.name || 'attachment') + ' · ' + Math.max(1, Math.ceil(uploaded.size / 1024)) + ' KB';
      el.attachBar.classList.remove('hidden');
    } catch (err) {
      toast(err.message);
    }
  });

  async function sendMessage() {
    const conv = findConv(state.selected);
    const text = el.draft.value.trim();
    const attachment = state.attachment;
    if (!conv || (!text && !attachment)) return;
    const reply = state.reply;
    el.draft.value = '';
    autoGrow();
    state.reply = null;
    el.replyBar.classList.add('hidden');
    state.attachment = null;
    el.attachBar.classList.add('hidden');
    try {
      await api('/api/message', {
        method: 'POST',
        body: JSON.stringify({
          conv: conv.id,
          text,
          reply_to: reply ? reply.id : null,
          blob: attachment || null,
          thumb: (attachment && attachment.thumb) || null,
        }),
      });
      state.lastKey = '';
      await refresh();
      const updated = findConv(conv.id);
      if (updated) {
        renderMessages(updated, true);
        renderChatHeader(updated);
      }
    } catch (err) {
      el.draft.value = text;
      autoGrow();
      state.reply = reply;
      if (reply) showReplyBar(reply);
      state.attachment = attachment;
      if (attachment) el.attachBar.classList.remove('hidden');
      toast(err.message);
    }
  }

  function showReplyBar(msg) {
    el.replyName.textContent = msg.from_name || 'Reply';
    el.replyBody.textContent = msg.text;
    el.replyBar.classList.remove('hidden');
    el.draft.focus();
  }

  el.replyClose.addEventListener('click', () => {
    state.reply = null;
    el.replyBar.classList.add('hidden');
  });

  el.emojiBtn.addEventListener('click', () => {
    const emoji = EMOJIS[Math.floor(Math.random() * EMOJIS.length)];
    el.draft.value += emoji;
    autoGrow();
    el.draft.focus();
  });

  // ---------------------------------------------------------------- sheets
  function openSheet(sheet) {
    el.scrim.classList.remove('hidden');
    sheet.classList.remove('hidden');
  }
  function closeSheets() {
    el.scrim.classList.add('hidden');
    [el.newSheet, el.profileSheet, el.msgSheet].forEach((s) => s.classList.add('hidden'));
  }
  el.scrim.addEventListener('click', closeSheets);

  el.newChat.addEventListener('click', () => {
    state.picked.clear();
    state.found = [];
    el.findName.value = '';
    el.groupName.value = '';
    renderPeople();
    openSheet(el.newSheet);
  });

  el.findForm.addEventListener('submit', async (e) => {
    e.preventDefault();
    const name = el.findName.value.trim();
    if (name.length < 2) { toast('Type at least 2 letters of the name'); return; }
    try {
      const data = await api('/api/lookup', { method: 'POST', body: JSON.stringify({ name }) });
      state.found = data.people || [];
      if (!state.found.length) toast('No one here has that name');
      else if (state.found.length === 1) state.picked.add(state.found[0].id);
      renderPeople();
    } catch (err) {
      toast(err.message);
    }
  });

  function contacts() {
    const base = (state.snap ? state.snap.people : []).filter((p) => !state.me || p.id !== state.me.id);
    const extra = state.found.filter((p) => !base.some((b) => b.id === p.id));
    return base.concat(extra);
  }

  function renderPeople() {
    const people = contacts();
    el.peopleList.innerHTML = people.length ? people.map((p) => `
      <button class="person ${state.picked.has(p.id) ? 'picked' : ''}" data-id="${esc(p.id)}">
        <span class="avatar small" style="background:${colorOf(p.color)}">${esc(initials(p.name))}</span>
        <span class="pname">${esc(p.name)}${p.online ? ' · online' : ''}</span>
        <span class="check">${state.picked.has(p.id) ? '✓' : ''}</span>
      </button>`).join('') : '<p class="sheet-sub">No contacts yet. Search a name above to start the first chat.</p>';
    el.groupNameWrap.classList.toggle('hidden', state.picked.size < 2);
    el.startChat.disabled = state.picked.size === 0;
    el.startChat.textContent = state.picked.size > 1 ? `Start group (${state.picked.size})` : 'Start chat';
  }

  el.peopleList.addEventListener('click', (e) => {
    const btn = e.target.closest('.person');
    if (!btn) return;
    const id = btn.dataset.id;
    if (state.picked.has(id)) state.picked.delete(id); else state.picked.add(id);
    renderPeople();
  });

  el.startChat.addEventListener('click', async () => {
    if (!state.picked.size) return;
    el.startChat.disabled = true;
    const payload = JSON.stringify({
      members: Array.from(state.picked),
      title: el.groupName.value.trim(),
    });
    try {
      let data;
      try {
        data = await api('/api/conversation', { method: 'POST', body: payload });
      } catch (err) {
        if (!err.offline) throw err;
        await new Promise((resolve) => setTimeout(resolve, 500));
        data = await api('/api/conversation', { method: 'POST', body: payload });
      }
      closeSheets();
      await refresh();
      if (data.id) openChat(data.id);
    } catch (err) {
      toast(err.message);
    } finally {
      el.startChat.disabled = false;
    }
  });

  el.profileBtn.addEventListener('click', () => {
    updateProfile();
    openSheet(el.profileSheet);
  });

  function updateProfile() {
    if (!state.me) return;
    el.profileBtn.textContent = initials(state.me.name);
    el.profileBtn.style.background = colorOf(state.me.color);
    el.profileAvatar.textContent = initials(state.me.name);
    el.profileAvatar.style.background = colorOf(state.me.color);
    el.profileName.textContent = state.me.name;
    el.profileSpace.textContent = (location.host || 'your space') + ' · your space';
    el.installBtn.classList.toggle('hidden', !state.installEvent);
    const canNotify = 'Notification' in window;
    const granted = canNotify && Notification.permission === 'granted';
    el.notifyBtn.classList.toggle('hidden', !canNotify || granted);
    el.notifyBtn.textContent = 'Enable message notifications';
  }

  el.notifyBtn.addEventListener('click', async () => {
    if (!('Notification' in window)) return;
    try {
      const permission = await Notification.requestPermission();
      if (permission !== 'granted') {
        toast('Notifications stay off');
        return;
      }
      const subscribed = await enablePush();
      toast(subscribed ? 'Notifications on, even when closed' : 'Browser cannot do push');
      updateProfile();
    } catch (err) {
      toast('Could not turn on notifications');
    }
  });

  el.signOut.addEventListener('click', () => {
    closeSheets();
    signOut();
  });

  window.addEventListener('beforeinstallprompt', (e) => {
    e.preventDefault();
    state.installEvent = e;
    el.installBtn.classList.remove('hidden');
  });

  el.installBtn.addEventListener('click', async () => {
    if (!state.installEvent) return;
    state.installEvent.prompt();
    try { await state.installEvent.userChoice; } catch (err) { /* dismissed */ }
    state.installEvent = null;
    el.installBtn.classList.add('hidden');
  });

  // message actions
  el.messages.addEventListener('click', (e) => {
    const earlier = e.target.closest('#loadEarlier');
    if (earlier) {
      loadEarlier(earlier.dataset.before);
      return;
    }
    const bubble = e.target.closest('.bubble');
    if (!bubble) return;
    const conv = findConv(state.selected);
    const msg = conv && conv.messages.find((m) => m.id === Number(bubble.dataset.id));
    if (!msg) return;
    state.actionMsg = msg;
    const mine = !!(state.me && msg.from === state.me.id);
    el.deleteAction.classList.toggle('hidden', !mine);
    openSheet(el.msgSheet);
  });

  async function loadEarlier(before) {
    const conv = findConv(state.selected);
    if (!conv) return;
    try {
      const data = await api('/api/messages?conv=' + conv.id + '&before=' + before);
      conv.messages = (data.messages || []).concat(conv.messages);
      conv.has_more = !!data.has_more;
      renderMessages(conv, false);
    } catch (err) {
      toast(err.message);
    }
  }

  el.reactionRow.innerHTML = EMOJIS.map((emoji) => `<button data-emoji="${esc(emoji)}">${esc(emoji)}</button>`).join('');

  el.reactionRow.addEventListener('click', async (e) => {
    const btn = e.target.closest('button');
    if (!btn || !state.actionMsg) return;
    try {
      await api('/api/react', {
        method: 'POST',
        body: JSON.stringify({ message: state.actionMsg.id, emoji: btn.dataset.emoji }),
      });
      closeSheets();
      await refresh();
    } catch (err) {
      toast(err.message);
    }
  });

  el.replyAction.addEventListener('click', () => {
    if (!state.actionMsg) return;
    state.reply = state.actionMsg;
    showReplyBar(state.actionMsg);
    closeSheets();
  });

  el.copyAction.addEventListener('click', async () => {
    if (!state.actionMsg) return;
    try {
      await navigator.clipboard.writeText(state.actionMsg.text);
      toast('Copied');
    } catch (err) {
      toast('Could not copy');
    }
    closeSheets();
  });

  el.deleteAction.addEventListener('click', async () => {
    if (!state.actionMsg) return;
    if (!window.confirm('Delete this message for everyone? This cannot be undone.')) return;
    try {
      await api('/api/delete-message', {
        method: 'POST',
        body: JSON.stringify({ id: state.actionMsg.id }),
      });
      closeSheets();
      await refresh();
    } catch (err) {
      toast(err.message);
    }
  });

  el.deleteAccount.addEventListener('click', async () => {
    const pin = window.prompt('Delete your account and all your messages? Type your PIN to confirm.');
    if (!pin) return;
    try {
      await api('/api/delete-account', {
        method: 'POST',
        body: JSON.stringify({ pin }),
      });
      closeSheets();
      signOut();
      toast('Account deleted');
    } catch (err) {
      toast(err.message);
    }
  });

  // ---------------------------------------------------------------- boot
  function boot() {
    setAuthMode('signup');
    const params = new URLSearchParams(location.search);
    state.invite = params.get('invite') || '';
    if (!state.token) {
      showAuth('');
    } else {
      enterApp().catch((err) => {
        if (err.status === 401) {
          localStorage.removeItem(TOKEN_KEY);
          state.token = '';
          showAuth('Please sign in again.');
        } else {
          showAuth(err.message);
        }
      });
    }

    if ('serviceWorker' in navigator) {
      navigator.serviceWorker.register('/sw.js').catch(() => {});
      navigator.serviceWorker.addEventListener('message', (event) => {
        const wanted = event.data && event.data.openConv;
        if (wanted) openChat(Number(wanted));
      });
    }

    // Deep link into a chat from a notification or a reload (#chat-N, ?chat=N).
    const query = new URLSearchParams(location.search);
    const wanted = query.get('chat') || (/^#chat-(\d+)$/.exec(location.hash) || [])[1];
    if (wanted && state.token) {
      setTimeout(() => {
        const conv = findConv(Number(wanted));
        if (conv) openChat(conv.id);
      }, 900);
    }

    document.addEventListener('visibilitychange', () => {
      if (!document.hidden && state.token) refresh();
    });
  }

  boot();
})();
