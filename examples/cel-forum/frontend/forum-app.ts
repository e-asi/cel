(() => {
  interface AppState {
    lang: 'zh' | 'en';
    user: UserPublic | null;
    categories: CategoryInfo[];
    topTags: TagCount[];
    leaders: LeaderEntry[];
    pulse: RuntimePulse;
    liveWs: boolean;
    feed: 'latest' | 'hot' | 'top' | 'unsolved';
    categorySlug: string;
    activeTag: string;
    searchQuery: string;
    topics: Topic[];
    pendingLiveTopics: number;
    currentDetail: TopicDetailView | null;
    replyToFloor: number | null;
    replyDraft: string;
  }

  const state: AppState = {
    lang: 'zh',
    user: null,
    categories: [],
    topTags: [],
    leaders: [],
    pulse: {
      wal_seq: 0,
      total_topics: 0,
      total_posts: 0,
      total_users: 0,
      shared_table_bytes: 0,
      online_viewers: 1,
      ws_url: '',
      sandbox_enabled: true,
    },
    liveWs: false,
    feed: 'latest',
    categorySlug: '',
    activeTag: '',
    searchQuery: '',
    topics: [],
    pendingLiveTopics: 0,
    currentDetail: null,
    replyToFloor: null,
    replyDraft: '',
  };

  let searchTimer: number | null = null;
  let readHeartbeatTimer: number | null = null;

  function el<T extends HTMLElement>(id: string): T {
    return document.getElementById(id) as T;
  }

  function t(zh: string, en: string): string {
    return state.lang === 'zh' ? zh : en;
  }

  function notify(message: string, kind: 'info' | 'good' | 'error' = 'info'): void {
    const stack = el('toast-stack');
    if (!stack) return;
    const item = document.createElement('div');
    item.className = `toast${kind === 'error' ? ' toast-error' : kind === 'good' ? ' toast-good' : ''}`;
    item.textContent = message;
    stack.appendChild(item);
    window.setTimeout(() => {
      if (item.parentNode) item.parentNode.removeChild(item);
    }, 3600);
  }

  function formatRelativeTime(tsMs: number): string {
    const diffSec = Math.max(0, Math.floor((Date.now() - tsMs) / 1000));
    if (diffSec < 60) return t('刚刚', 'just now');
    const mins = Math.floor(diffSec / 60);
    if (mins < 60) return t(`${mins} 分钟前`, `${mins}m ago`);
    const hours = Math.floor(mins / 60);
    if (hours < 24) return t(`${hours} 小时前`, `${hours}h ago`);
    const days = Math.floor(hours / 24);
    return t(`${days} 天前`, `${days}d ago`);
  }

  function formatBytes(bytes: number): string {
    if (!bytes || bytes < 1024) return `${bytes || 0} B`;
    if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
    return `${(bytes / (1024 * 1024)).toFixed(2)} MiB`;
  }

  function trustShortLabel(tl: TrustLevel): string {
    switch (tl) {
      case 'Admin': return 'Admin';
      case 'TL2Regular': return 'TL2';
      case 'TL1Member': return 'TL1';
      default: return 'TL0';
    }
  }

  function kindBadgeInfo(kind: TopicKind): { label: string; cls: string } {
    switch (kind) {
      case 'Question': return { label: t('问答', 'Q&A'), cls: 'badge-good' };
      case 'ProposalRfc': return { label: 'RFC', cls: 'badge-violet' };
      case 'ReleaseNote': return { label: t('发布', 'Release'), cls: 'badge-accent' };
      case 'Showcase': return { label: t('作品', 'Showcase'), cls: 'badge-warn' };
      case 'Wiki': return { label: 'Wiki', cls: 'badge-accent' };
      default: return { label: t('讨论', 'Discuss'), cls: '' };
    }
  }

  function makeAvatar(username: string, hue: number): HTMLElement {
    const av = document.createElement('div');
    av.className = 'avatar';
    av.style.background = `hsl(${hue % 360}, 78%, 72%)`;
    av.textContent = (username || '?').slice(0, 2).toUpperCase();
    return av;
  }

  function findCategory(slug: string): CategoryInfo | undefined {
    return state.categories.find((c) => c.slug === slug);
  }

  function renderPulseAndHeader(): void {
    const dot = el('pulse-dot');
    const mode = el('pulse-mode');
    const wal = el('pulse-wal');
    const mem = el('pulse-mem');
    const counts = el('pulse-counts');
    const online = el('pulse-online');
    const sb = el('pulse-sandbox');

    if (dot) dot.className = state.liveWs ? 'pulse-dot' : 'pulse-dot polling';
    if (mode) mode.textContent = state.liveWs ? 'Cel OTP · WS Live' : 'Cel OTP · Sync';
    if (wal) wal.textContent = `WAL #${state.pulse.wal_seq}`;
    if (mem) mem.textContent = `Shared Tables ${formatBytes(state.pulse.shared_table_bytes)}`;
    if (counts) {
      counts.textContent = `${state.pulse.total_topics} ${t('话题', 'topics')} · ${state.pulse.total_posts} ${t('楼层', 'posts')}`;
    }
    if (online) {
      online.textContent = `${Math.max(1, state.pulse.online_viewers)} ${t('在线', 'online')}`;
    }
    if (sb) {
      sb.className = state.pulse.sandbox_enabled ? 'badge badge-good' : 'badge badge-warn';
      sb.textContent = state.pulse.sandbox_enabled
        ? t('帖内沙箱 --no-io 就绪', 'Sandbox --no-io Ready')
        : t('沙箱未启用', 'Sandbox Disabled');
    }

    const langBtn = el('btn-lang');
    if (langBtn) langBtn.textContent = state.lang === 'zh' ? 'EN' : '中文';

    const newTopicBtn = el('btn-new-topic');
    if (newTopicBtn) newTopicBtn.textContent = t('+ 发起话题', '+ New Topic');

    const searchInput = el<HTMLInputElement>('search-input');
    if (searchInput) {
      searchInput.placeholder = t(
        '搜索话题、API、错误码或标签 (按 / 聚焦)…',
        'Search topics, APIs, diagnostics or tags (press /)…'
      );
    }

    const lblFeeds = el('lbl-feeds');
    const lblCats = el('lbl-categories');
    const lblTags = el('lbl-tags');
    const lblTrust = el('lbl-trust-card');
    const lblLeaders = el('lbl-leaders');
    if (lblFeeds) lblFeeds.textContent = t('信息流', 'Feeds');
    if (lblCats) lblCats.textContent = t('六大版块', 'Categories');
    if (lblTags) lblTags.textContent = t('热门标签', 'Popular Tags');
    if (lblTrust) lblTrust.textContent = t('社区信任等级', 'Trust Progression');
    if (lblLeaders) lblLeaders.textContent = t('解题与贡献榜', 'Top Contributors');

    const authSlot = el('auth-slot');
    if (authSlot) {
      authSlot.textContent = '';
      if (state.user) {
        const wrap = document.createElement('div');
        wrap.style.display = 'flex';
        wrap.style.alignItems = 'center';
        wrap.style.gap = '8px';

        const pill = document.createElement('span');
        pill.className = 'badge badge-accent';
        pill.textContent = `@${state.user.username} · ${trustShortLabel(state.user.trust_level)}`;
        wrap.appendChild(pill);

        const outBtn = document.createElement('button');
        outBtn.type = 'button';
        outBtn.className = 'btn btn-sm btn-ghost';
        outBtn.textContent = t('退出', 'Sign out');
        outBtn.addEventListener('click', async () => {
          try {
            await window.ForumApi.logout();
            state.user = null;
            renderAllSidebars();
            if (state.currentDetail) await loadTopicDetail(state.currentDetail.topic.id);
            notify(t('已安全退出登录', 'Signed out'), 'info');
          } catch (err) {
            notify(err instanceof Error ? err.message : String(err), 'error');
          }
        });
        wrap.appendChild(outBtn);
        authSlot.appendChild(wrap);
      } else {
        const loginBtn = document.createElement('button');
        loginBtn.type = 'button';
        loginBtn.className = 'btn btn-sm';
        loginBtn.textContent = t('登录 / 注册', 'Sign in / Join');
        loginBtn.addEventListener('click', () => openAuthModal('login'));
        authSlot.appendChild(loginBtn);
      }
    }
  }

  function renderSidebars(): void {
    // 1. Feeds
    const feedNav = el('feed-nav');
    if (feedNav) {
      feedNav.textContent = '';
      const feeds: Array<{ id: AppState['feed']; zh: string; en: string }> = [
        { id: 'latest', zh: '⚡ 最新活跃', en: '⚡ Latest' },
        { id: 'hot', zh: '🔥 社区热榜', en: '🔥 Hot' },
        { id: 'top', zh: '🏆 精华高赞', en: '🏆 Top' },
        { id: 'unsolved', zh: '❓ 待解问答', en: '❓ Unsolved Q&A' },
      ];
      for (const f of feeds) {
        const btn = document.createElement('button');
        btn.type = 'button';
        const active = !state.currentDetail && !state.searchQuery && state.feed === f.id;
        btn.className = `nav-item${active ? ' active' : ''}`;
        const span = document.createElement('span');
        span.textContent = t(f.zh, f.en);
        btn.appendChild(span);
        btn.addEventListener('click', () => {
          state.feed = f.id;
          state.searchQuery = '';
          const si = el<HTMLInputElement>('search-input');
          if (si) si.value = '';
          if (state.categorySlug) {
            window.location.hash = `#/c/${state.categorySlug}`;
          } else {
            window.location.hash = '#/';
          }
          void refreshTopics();
        });
        feedNav.appendChild(btn);
      }
    }

    // 2. Categories
    const catNav = el('category-nav');
    if (catNav) {
      catNav.textContent = '';
      const allBtn = document.createElement('button');
      allBtn.type = 'button';
      allBtn.className = `nav-item${!state.currentDetail && state.categorySlug === '' ? ' active' : ''}`;
      const allLbl = document.createElement('span');
      allLbl.textContent = t('全部版块', 'All Categories');
      allBtn.appendChild(allLbl);
      allBtn.addEventListener('click', () => {
        state.categorySlug = '';
        state.activeTag = '';
        window.location.hash = '#/';
      });
      catNav.appendChild(allBtn);

      for (const c of state.categories) {
        const btn = document.createElement('button');
        btn.type = 'button';
        btn.className = `nav-item${!state.currentDetail && state.categorySlug === c.slug ? ' active' : ''}`;

        const left = document.createElement('span');
        left.className = 'cat-label-wrap';
        const dot = document.createElement('span');
        dot.className = 'cat-dot';
        dot.style.background = c.color_hex;
        left.appendChild(dot);

        const nameSpan = document.createElement('span');
        nameSpan.textContent = state.lang === 'zh' ? c.name_zh : c.name_en;
        left.appendChild(nameSpan);
        btn.appendChild(left);

        const cnt = document.createElement('span');
        cnt.className = 'nav-count';
        cnt.textContent = String(c.topic_count);
        btn.appendChild(cnt);

        btn.addEventListener('click', () => {
          state.activeTag = '';
          window.location.hash = `#/c/${c.slug}`;
        });
        catNav.appendChild(btn);
      }
    }

    // 3. Popular Tags
    const tagCloud = el('tag-cloud');
    if (tagCloud) {
      tagCloud.textContent = '';
      for (const tg of state.topTags) {
        const pill = document.createElement('button');
        pill.type = 'button';
        pill.className = `tag-pill${state.activeTag === tg.tag ? ' active' : ''}`;
        pill.textContent = `#${tg.tag} (${tg.count})`;
        pill.addEventListener('click', () => {
          if (state.activeTag === tg.tag) {
            state.activeTag = '';
            window.location.hash = '#/';
          } else {
            window.location.hash = `#/tag/${encodeURIComponent(tg.tag)}`;
          }
        });
        tagCloud.appendChild(pill);
      }
    }

    // 4. Trust Level Card
    const trustBox = el('trust-progress-box');
    if (trustBox) {
      trustBox.textContent = '';
      if (!state.user) {
        const p = document.createElement('p');
        p.style.margin = '0 0 10px 0';
        p.style.fontSize = '13px';
        p.style.color = 'var(--muted)';
        p.textContent = t(
          '注册即可发帖提问、在浏览器内一键沙箱运行 .cer 代码；阅读满 5 帖 / 20 楼 / 10 分钟自动晋升 TL1 解锁 Wiki 协同编辑！',
          'Join to post questions and run .cer blocks in-browser. Read 5 topics / 20 floors / 10 mins to auto-promote to TL1 Wiki editor!'
        );
        trustBox.appendChild(p);
        const btn = document.createElement('button');
        btn.type = 'button';
        btn.className = 'btn btn-primary btn-sm';
        btn.textContent = t('立即加入社区', 'Create Account');
        btn.addEventListener('click', () => openAuthModal('register'));
        trustBox.appendChild(btn);
      } else {
        const u = state.user;
        const badgeRow = document.createElement('div');
        badgeRow.style.marginBottom = '8px';
        const b = document.createElement('span');
        b.className = 'badge badge-good';
        b.textContent = `${u.display_name} · ${trustShortLabel(u.trust_level)}`;
        badgeRow.appendChild(b);
        trustBox.appendChild(badgeRow);

        const statsLine = document.createElement('div');
        statsLine.style.fontSize = '12.5px';
        statsLine.style.color = 'var(--muted)';
        statsLine.textContent = u.trust_rank === 0
          ? t(
              `晋升 TL1 进度：已读 ${u.topics_entered}/5 话题 · ${u.posts_read}/20 楼 · ${Math.floor(u.read_seconds / 60)}/10 分钟`,
              `TL1 progress: ${u.topics_entered}/5 topics · ${u.posts_read}/20 posts · ${Math.floor(u.read_seconds / 60)}/10m`
            )
          : t(
              `已解锁协作 Wiki 与 RFC 提案 · 获采纳 ${u.solutions_count} 次 · 获赞 ${u.likes_received}`,
              `Wiki & RFC unlocked · ${u.solutions_count} solutions · ${u.likes_received} likes`
            );
        trustBox.appendChild(statsLine);
      }
    }

    // 5. Leaders
    const leadersList = el('leaders-list');
    if (leadersList) {
      leadersList.textContent = '';
      for (const ld of state.leaders) {
        const row = document.createElement('div');
        row.className = 'leader-row';

        const left = document.createElement('div');
        left.style.display = 'flex';
        left.style.alignItems = 'center';
        left.style.gap = '8px';
        const av = makeAvatar(ld.username, ld.avatar_hue);
        av.style.width = '26px';
        av.style.height = '26px';
        av.style.fontSize = '11px';
        left.appendChild(av);

        const nm = document.createElement('span');
        nm.textContent = `@${ld.username}`;
        left.appendChild(nm);
        row.appendChild(left);

        const right = document.createElement('span');
        right.className = 'badge';
        right.textContent = `✓${ld.solutions_count} · ♥${ld.likes_received}`;
        row.appendChild(right);
        leadersList.appendChild(row);
      }
    }
  }

  function renderAllSidebars(): void {
    renderPulseAndHeader();
    renderSidebars();
  }

  function renderFeedStage(): void {
    const stage = el('main-stage');
    if (!stage) return;
    stage.textContent = '';

    // Active Category or Search Banner
    const banner = document.createElement('div');
    banner.className = 'feed-banner';
    const left = document.createElement('div');
    const title = document.createElement('h1');
    title.className = 'feed-banner-title';
    const desc = document.createElement('p');
    desc.className = 'feed-banner-desc';

    if (state.searchQuery) {
      title.textContent = t(`搜索：“${state.searchQuery}”`, `Search: "${state.searchQuery}"`);
      desc.textContent = t(
        `基于 bag_table 双语倒排索引命中 ${state.topics.length} 个话题`,
        `${state.topics.length} topics matched via bilingual bag_table inverted index`
      );
    } else if (state.activeTag) {
      title.textContent = `#${state.activeTag}`;
      desc.textContent = t('按标签聚合的话题流', 'Topics filtered by tag');
    } else if (state.categorySlug) {
      const cat = findCategory(state.categorySlug);
      title.textContent = cat ? (state.lang === 'zh' ? cat.name_zh : cat.name_en) : state.categorySlug;
      desc.textContent = cat ? (state.lang === 'zh' ? cat.desc_zh : cat.desc_en) : '';
    } else {
      title.textContent = t('Cel 开发者社区论坛', 'Cel Developer Community Forum');
      desc.textContent = t(
        '纯 Cel OTP 监督树 + DETS/WAL 持久化 + ZSet 热榜 + 帖内 .cer 代码块一键沙箱验证',
        '100% Pure-Cel OTP Supervision + DETS/WAL + ZSet Hot Feed + 1-Click In-Post .cer Sandbox'
      );
    }
    left.appendChild(title);
    left.appendChild(desc);
    banner.appendChild(left);
    stage.appendChild(banner);

    if (state.pendingLiveTopics > 0) {
      const liveBar = document.createElement('div');
      liveBar.className = 'live-update-bar';
      liveBar.textContent = t(
        `✨ 有 ${state.pendingLiveTopics} 条新动态，点击立即刷新列表`,
        `✨ ${state.pendingLiveTopics} new update(s) — click to refresh`
      );
      liveBar.addEventListener('click', () => {
        state.pendingLiveTopics = 0;
        void refreshTopics();
      });
      stage.appendChild(liveBar);
    }

    const list = document.createElement('div');
    list.className = 'topic-list';

    if (state.topics.length === 0) {
      const empty = document.createElement('div');
      empty.className = 'side-card';
      empty.textContent = t('暂无匹配的话题。', 'No matching topics found.');
      list.appendChild(empty);
    }

    for (const tp of state.topics) {
      const row = document.createElement('article');
      row.className = 'topic-row';
      row.addEventListener('click', () => {
        window.location.hash = `#/t/${tp.id}`;
      });

      row.appendChild(makeAvatar(tp.author_username, tp.author_hue));

      const main = document.createElement('div');
      main.className = 'topic-main';

      const titleLine = document.createElement('div');
      titleLine.className = 'topic-title-line';

      if (tp.is_pinned) {
        const pin = document.createElement('span');
        pin.className = 'badge badge-accent';
        pin.textContent = t('置顶', 'Pinned');
        titleLine.appendChild(pin);
      }

      const kb = kindBadgeInfo(tp.kind);
      const kindSpan = document.createElement('span');
      kindSpan.className = `badge ${kb.cls}`.trim();
      kindSpan.textContent = kb.label;
      titleLine.appendChild(kindSpan);

      if (tp.solution_post_id) {
        const sol = document.createElement('span');
        sol.className = 'badge badge-good';
        sol.textContent = t('✓ 已解决', '✓ Solved');
        titleLine.appendChild(sol);
      }

      if (tp.is_wiki) {
        const wk = document.createElement('span');
        wk.className = 'badge badge-accent';
        wk.textContent = 'Wiki';
        titleLine.appendChild(wk);
      }

      if (tp.proposal_stage) {
        const st = document.createElement('span');
        st.className = 'badge badge-violet';
        st.textContent = tp.proposal_stage;
        titleLine.appendChild(st);
      }

      if (tp.release_meta) {
        const rel = document.createElement('span');
        rel.className = 'badge badge-accent';
        rel.textContent = `v${tp.release_meta.version}`;
        titleLine.appendChild(rel);
      }

      if (tp.has_runnable_cer) {
        const cer = document.createElement('span');
        cer.className = 'badge badge-warn';
        cer.textContent = '▶ .cer';
        titleLine.appendChild(cer);
      }

      const h3 = document.createElement('h3');
      h3.className = 'topic-title';
      h3.textContent = tp.title;
      titleLine.appendChild(h3);
      main.appendChild(titleLine);

      if (tp.excerpt) {
        const ex = document.createElement('p');
        ex.className = 'topic-excerpt';
        ex.textContent = tp.excerpt;
        main.appendChild(ex);
      }

      const meta = document.createElement('div');
      meta.className = 'topic-meta-line';

      const cat = findCategory(tp.category_slug);
      if (cat) {
        const catSpan = document.createElement('span');
        catSpan.style.color = cat.color_hex;
        catSpan.style.fontWeight = '600';
        catSpan.textContent = state.lang === 'zh' ? cat.name_zh : cat.name_en;
        meta.appendChild(catSpan);
      }

      const authSpan = document.createElement('span');
      authSpan.textContent = `@${tp.author_username} · ${formatRelativeTime(tp.bumped_ms)}`;
      meta.appendChild(authSpan);

      for (const tg of tp.tags) {
        const tSpan = document.createElement('span');
        tSpan.className = 'tag-pill';
        tSpan.textContent = `#${tg}`;
        tSpan.addEventListener('click', (ev) => {
          ev.stopPropagation();
          window.location.hash = `#/tag/${encodeURIComponent(tg)}`;
        });
        meta.appendChild(tSpan);
      }
      main.appendChild(meta);
      row.appendChild(main);

      const stats = document.createElement('div');
      stats.className = 'topic-stats';
      const cols: Array<[number, string]> = [
        [tp.reply_count, t('回复', 'replies')],
        [tp.like_count, t('赞', 'likes')],
        [tp.view_count, t('浏览', 'views')],
      ];
      for (const [val, lbl] of cols) {
        const c = document.createElement('div');
        c.className = 'stat-col';
        const vEl = document.createElement('span');
        vEl.className = 'stat-val';
        vEl.textContent = String(val);
        const lEl = document.createElement('span');
        lEl.className = 'stat-lbl';
        lEl.textContent = lbl;
        c.appendChild(vEl);
        c.appendChild(lEl);
        stats.appendChild(c);
      }
      row.appendChild(stats);
      list.appendChild(row);
    }

    stage.appendChild(list);
  }

  function insertIntoReplyBox(snippet: string): void {
    const formatted = `\`\`\`cer\n${snippet.trim()}\n\`\`\`\n`;
    const replyTa = document.getElementById('reply-textarea') as HTMLTextAreaElement | null;
    if (replyTa) {
      replyTa.value = replyTa.value
        ? `${replyTa.value.trimEnd()}\n\n${formatted}`
        : formatted;
      state.replyDraft = replyTa.value;
      replyTa.focus();
      replyTa.scrollIntoView({ behavior: 'smooth', block: 'center' });
      return;
    }
    state.replyDraft = formatted;
  }

  function renderTopicDetailStage(): void {
    const stage = el('main-stage');
    const detail = state.currentDetail;
    if (!stage || !detail) return;
    stage.textContent = '';

    const tp = detail.topic;
    const likedSet = new Set(detail.liked_post_ids || []);

    // Header Card
    const head = document.createElement('section');
    head.className = 'topic-detail-head';

    const topNav = document.createElement('div');
    topNav.style.display = 'flex';
    topNav.style.alignItems = 'center';
    topNav.style.justifyContent = 'space-between';
    topNav.style.flexWrap = 'wrap';
    topNav.style.gap = '8px';

    const backBtn = document.createElement('button');
    backBtn.type = 'button';
    backBtn.className = 'btn btn-sm';
    backBtn.textContent = t('← 返回话题列表', '← Back to Topics');
    backBtn.addEventListener('click', () => {
      window.location.hash = state.categorySlug ? `#/c/${state.categorySlug}` : '#/';
    });
    topNav.appendChild(backBtn);

    const roomMeta = document.createElement('div');
    roomMeta.style.display = 'flex';
    roomMeta.style.alignItems = 'center';
    roomMeta.style.gap = '8px';

    const viewerBadge = document.createElement('span');
    viewerBadge.id = 'topic-room-viewers';
    viewerBadge.className = 'badge badge-accent';
    viewerBadge.textContent = `${Math.max(1, detail.viewers)} ${t('人正在阅读', 'viewing')}`;
    roomMeta.appendChild(viewerBadge);

    const typingBadge = document.createElement('span');
    typingBadge.id = 'topic-room-typing';
    typingBadge.className = detail.typing_users.length > 0 ? 'badge badge-violet' : 'badge badge-violet hidden';
    if (detail.typing_users.length > 0) {
      typingBadge.textContent = `${detail.typing_users.join(', ')} ${t('正在输入…', 'typing…')}`;
    }
    roomMeta.appendChild(typingBadge);
    topNav.appendChild(roomMeta);
    head.appendChild(topNav);

    const h1 = document.createElement('h1');
    h1.className = 'topic-detail-title';
    h1.textContent = tp.title;
    head.appendChild(h1);

    const badgeLine = document.createElement('div');
    badgeLine.className = 'topic-meta-line';

    const cat = findCategory(tp.category_slug);
    if (cat) {
      const cb = document.createElement('span');
      cb.className = 'badge';
      cb.style.borderColor = cat.color_hex;
      cb.style.color = cat.color_hex;
      cb.textContent = state.lang === 'zh' ? cat.name_zh : cat.name_en;
      badgeLine.appendChild(cb);
    }

    const kb = kindBadgeInfo(tp.kind);
    const kSpan = document.createElement('span');
    kSpan.className = `badge ${kb.cls}`.trim();
    kSpan.textContent = kb.label;
    badgeLine.appendChild(kSpan);

    if (tp.proposal_stage) {
      const ps = document.createElement('span');
      ps.className = 'badge badge-violet';
      ps.textContent = `Stage: ${tp.proposal_stage}`;
      badgeLine.appendChild(ps);
    }

    if (tp.release_meta) {
      const rm = document.createElement('span');
      rm.className = 'badge badge-accent';
      rm.textContent = `Release v${tp.release_meta.version} (${tp.release_meta.git_tag})`;
      badgeLine.appendChild(rm);
    }

    if (tp.solution_post_id) {
      const solvedPost = detail.posts.find((p) => p.id === tp.solution_post_id);
      const sb = document.createElement('a');
      sb.className = 'badge badge-good';
      sb.href = solvedPost ? `#floor-${solvedPost.floor_no}` : '#';
      sb.addEventListener('click', (ev) => {
        ev.preventDefault();
        if (solvedPost) {
          const target = document.getElementById(`post-card-${solvedPost.id}`);
          if (target) target.scrollIntoView({ behavior: 'smooth', block: 'center' });
        }
      });
      sb.textContent = solvedPost
        ? t(`✓ 已采纳 #${solvedPost.floor_no} 楼最佳答案`, `✓ Solved at #${solvedPost.floor_no}`)
        : t('✓ 已解决', '✓ Solved');
      badgeLine.appendChild(sb);
    }

    for (const tg of tp.tags) {
      const pill = document.createElement('span');
      pill.className = 'tag-pill';
      pill.textContent = `#${tg}`;
      pill.addEventListener('click', () => {
        window.location.hash = `#/tag/${encodeURIComponent(tg)}`;
      });
      badgeLine.appendChild(pill);
    }

    head.appendChild(badgeLine);
    stage.appendChild(head);

    // Floors List
    const floorList = document.createElement('div');
    floorList.className = 'floor-list';

    const canSolveTopic = Boolean(
      state.user
      && tp.kind === 'Question'
      && (state.user.id === tp.author_id || state.user.trust_rank >= 3)
    );

    for (const post of detail.posts) {
      const isSolution = tp.solution_post_id === post.id;
      const card = document.createElement('article');
      card.id = `post-card-${post.id}`;
      card.className = `post-card${isSolution ? ' is-solution' : ''}`;

      const pHead = document.createElement('div');
      pHead.className = 'post-head';

      const authorBox = document.createElement('div');
      authorBox.className = 'post-author-box';
      authorBox.appendChild(makeAvatar(post.author_username, post.author_hue));

      const authorText = document.createElement('div');
      const nameSpan = document.createElement('span');
      nameSpan.className = 'post-author-name';
      nameSpan.textContent = `@${post.author_username}`;
      authorText.appendChild(nameSpan);

      const tlBadge = document.createElement('span');
      tlBadge.className = 'badge';
      tlBadge.style.marginLeft = '6px';
      tlBadge.textContent = trustShortLabel(post.author_trust);
      authorText.appendChild(tlBadge);

      if (post.is_wiki_post) {
        const wkBadge = document.createElement('span');
        wkBadge.className = 'badge badge-accent';
        wkBadge.style.marginLeft = '6px';
        wkBadge.textContent = `Wiki v${post.wiki_rev}`;
        authorText.appendChild(wkBadge);
      }

      if (isSolution) {
        const solBadge = document.createElement('span');
        solBadge.className = 'badge badge-good';
        solBadge.style.marginLeft = '6px';
        solBadge.textContent = t('✓ 最佳答案', '✓ Accepted Solution');
        authorText.appendChild(solBadge);
      }
      authorBox.appendChild(authorText);
      pHead.appendChild(authorBox);

      const floorMeta = document.createElement('div');
      floorMeta.className = 'post-floor-meta';
      if (post.reply_to_floor) {
        const repSpan = document.createElement('span');
        repSpan.textContent = `↪ #${post.reply_to_floor}`;
        floorMeta.appendChild(repSpan);
      }
      const timeSpan = document.createElement('span');
      timeSpan.textContent = `${formatRelativeTime(post.created_ms)} · #${post.floor_no}`;
      floorMeta.appendChild(timeSpan);
      pHead.appendChild(floorMeta);
      card.appendChild(pHead);

      const bodyEl = document.createElement('div');
      bodyEl.className = 'post-body';
      window.ForumMarkdown.renderInto(bodyEl, post.body_md, {
        lang: state.lang,
        sandboxEnabled: state.pulse.sandbox_enabled,
        onRunCode: (code) => window.CelSandboxDrawer.openWithCode(code),
      });
      card.appendChild(bodyEl);

      // Post Footer Actions
      const pFoot = document.createElement('div');
      pFoot.className = 'post-foot';

      const leftActs = document.createElement('div');
      leftActs.className = 'post-actions';

      const isLiked = likedSet.has(post.id);
      const likeBtn = document.createElement('button');
      likeBtn.type = 'button';
      likeBtn.className = `btn btn-sm${isLiked ? ' btn-good' : ''}`;
      likeBtn.textContent = `♥ ${post.like_count}`;
      likeBtn.addEventListener('click', async () => {
        if (!state.user) {
          openAuthModal('login');
          return;
        }
        try {
          const res = await window.ForumApi.toggleLike(post.id);
          post.like_count = res.like_count;
          if (res.liked) likedSet.add(post.id);
          else likedSet.delete(post.id);
          detail.liked_post_ids = Array.from(likedSet);
          renderTopicDetailStage();
        } catch (err) {
          notify(err instanceof Error ? err.message : String(err), 'error');
        }
      });
      leftActs.appendChild(likeBtn);

      const replyFloorBtn = document.createElement('button');
      replyFloorBtn.type = 'button';
      replyFloorBtn.className = 'btn btn-sm';
      replyFloorBtn.textContent = t(`回复 #${post.floor_no}`, `Reply #${post.floor_no}`);
      replyFloorBtn.addEventListener('click', () => {
        state.replyToFloor = post.floor_no;
        const indicator = document.getElementById('reply-target-indicator');
        if (indicator) {
          indicator.textContent = t(`正在回复 #${post.floor_no} 楼`, `Replying to #${post.floor_no}`);
          indicator.classList.remove('hidden');
        }
        const ta = document.getElementById('reply-textarea') as HTMLTextAreaElement | null;
        if (ta) {
          ta.focus();
          ta.scrollIntoView({ behavior: 'smooth', block: 'center' });
        }
      });
      leftActs.appendChild(replyFloorBtn);

      if (post.is_wiki_post) {
        const histBtn = document.createElement('button');
        histBtn.type = 'button';
        histBtn.className = 'btn btn-sm';
        histBtn.textContent = t(`🕑 修订历史 (${post.wiki_rev})`, `🕑 Revisions (${post.wiki_rev})`);
        histBtn.addEventListener('click', () => { void openRevisionsModal(post); });
        leftActs.appendChild(histBtn);
      }
      pFoot.appendChild(leftActs);

      const rightActs = document.createElement('div');
      rightActs.className = 'post-actions';

      const canEdit = Boolean(
        state.user
        && (
          state.user.id === post.author_id
          || state.user.trust_rank >= 3
          || (post.is_wiki_post && state.user.trust_rank >= 1)
        )
      );
      if (canEdit) {
        const editBtn = document.createElement('button');
        editBtn.type = 'button';
        editBtn.className = 'btn btn-sm';
        editBtn.textContent = post.is_wiki_post
          ? t('✎ 协同编辑 Wiki', '✎ Edit Wiki')
          : t('✎ 编辑', '✎ Edit');
        editBtn.addEventListener('click', () => openEditPostModal(post));
        rightActs.appendChild(editBtn);
      }

      if (canSolveTopic && post.floor_no > 1) {
        const solveBtn = document.createElement('button');
        solveBtn.type = 'button';
        solveBtn.className = isSolution ? 'btn btn-sm btn-good' : 'btn btn-sm';
        solveBtn.textContent = isSolution
          ? t('✓ 取消最佳答案', '✓ Unmark Solution')
          : t('✓ 采纳为最佳答案', '✓ Mark Solution');
        solveBtn.addEventListener('click', async () => {
          try {
            const nextId = isSolution ? null : post.id;
            const res = await window.ForumApi.markSolved(tp.id, nextId);
            detail.topic = res.topic;
            renderTopicDetailStage();
            notify(
              nextId ? t('已采纳为最佳答案！', 'Marked as Accepted Solution!') : t('已取消最佳答案标记', 'Solution unmarked'),
              'good'
            );
          } catch (err) {
            notify(err instanceof Error ? err.message : String(err), 'error');
          }
        });
        rightActs.appendChild(solveBtn);
      }

      pFoot.appendChild(rightActs);
      card.appendChild(pFoot);
      floorList.appendChild(card);
    }

    stage.appendChild(floorList);

    // Reply Composer
    const composer = document.createElement('section');
    composer.className = 'reply-composer-card';

    if (!state.user) {
      const promptP = document.createElement('p');
      promptP.style.margin = '0 0 10px 0';
      promptP.style.color = 'var(--muted)';
      promptP.textContent = t('登录后即可参与讨论、贴出可运行 .cer 代码或回答求助。', 'Sign in to reply and share runnable .cer snippets.');
      composer.appendChild(promptP);

      const btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'btn btn-primary';
      btn.textContent = t('登录 / 注册参与回复', 'Sign in to Reply');
      btn.addEventListener('click', () => openAuthModal('login'));
      composer.appendChild(btn);
    } else {
      const bar = document.createElement('div');
      bar.style.display = 'flex';
      bar.style.alignItems = 'center';
      bar.style.justifyContent = 'space-between';
      bar.style.marginBottom = '8px';

      const targetBadge = document.createElement('span');
      targetBadge.id = 'reply-target-indicator';
      targetBadge.className = state.replyToFloor ? 'badge badge-accent' : 'badge badge-accent hidden';
      if (state.replyToFloor) {
        targetBadge.textContent = t(`正在回复 #${state.replyToFloor} 楼`, `Replying to #${state.replyToFloor}`);
      }
      bar.appendChild(targetBadge);

      const tplBtn = document.createElement('button');
      tplBtn.type = 'button';
      tplBtn.className = 'btn btn-sm';
      tplBtn.textContent = t('+ 插入可运行 .cer 模板', '+ Insert Runnable .cer');
      tplBtn.addEventListener('click', () => {
        insertIntoReplyBox('module main.\nexport [main/0].\n\nmain(): i64 ->\n    42.');
      });
      bar.appendChild(tplBtn);
      composer.appendChild(bar);

      const ta = document.createElement('textarea');
      ta.id = 'reply-textarea';
      ta.className = 'textarea';
      ta.rows = 6;
      ta.placeholder = t(
        '支持 Markdown 与 ```cer 可运行代码块（读者可直接在帖内一键沙箱验证）…',
        'Supports Markdown and ```cer runnable code blocks…'
      );
      ta.value = state.replyDraft;
      ta.addEventListener('input', () => {
        state.replyDraft = ta.value;
        if (state.user) {
          window.ForumWs.sendTyping(tp.id, state.user.username);
        }
      });
      composer.appendChild(ta);

      const submitRow = document.createElement('div');
      submitRow.style.marginTop = '10px';
      submitRow.style.display = 'flex';
      submitRow.style.justifyContent = 'flex-end';
      submitRow.style.gap = '8px';

      const sendBtn = document.createElement('button');
      sendBtn.type = 'button';
      sendBtn.className = 'btn btn-primary';
      sendBtn.textContent = t('发送回复', 'Post Reply');
      sendBtn.addEventListener('click', async () => {
        const body = ta.value.trim();
        if (body.length < 2) {
          notify(t('请输入回复内容', 'Please enter a reply'), 'error');
          return;
        }
        sendBtn.disabled = true;
        try {
          const res = await window.ForumApi.createPost(tp.id, body, state.replyToFloor);
          state.replyDraft = '';
          state.replyToFloor = null;
          if (!detail.posts.some((p) => p.id === res.post.id)) {
            detail.posts.push(res.post);
            detail.topic.reply_count += 1;
          }
          renderTopicDetailStage();
          notify(t('回复已发布！', 'Reply posted!'), 'good');
        } catch (err) {
          notify(err instanceof Error ? err.message : String(err), 'error');
        } finally {
          sendBtn.disabled = false;
        }
      });
      submitRow.appendChild(sendBtn);
      composer.appendChild(submitRow);
    }

    stage.appendChild(composer);
  }

  // Modal Helpers
  function closeModal(): void {
    const backdrop = el('modal-backdrop');
    const card = el('modal-card');
    if (backdrop) backdrop.classList.add('hidden');
    if (card) card.textContent = '';
  }

  function openModalShell(titleText: string): HTMLElement {
    const backdrop = el('modal-backdrop');
    const card = el('modal-card');
    card.textContent = '';

    const head = document.createElement('div');
    head.className = 'modal-head';
    const h2 = document.createElement('h2');
    h2.className = 'modal-title';
    h2.textContent = titleText;
    head.appendChild(h2);

    const closeBtn = document.createElement('button');
    closeBtn.type = 'button';
    closeBtn.className = 'btn btn-sm';
    closeBtn.textContent = '✕';
    closeBtn.addEventListener('click', closeModal);
    head.appendChild(closeBtn);
    card.appendChild(head);

    const body = document.createElement('div');
    card.appendChild(body);
    backdrop.classList.remove('hidden');
    return body;
  }

  function openAuthModal(initialMode: 'login' | 'register'): void {
    let mode = initialMode;
    const renderForm = () => {
      const body = openModalShell(
        mode === 'login' ? t('登录 Cel 社区', 'Sign in to Cel Forums') : t('注册新账号', 'Create Cel Forum Account')
      );
      const form = document.createElement('form');
      form.className = 'form-grid';

      const uWrap = document.createElement('div');
      const uLbl = document.createElement('label');
      uLbl.className = 'field-label';
      uLbl.textContent = t('用户名 (小写字母/数字/下划线)', 'Username (lowercase a-z, 0-9, _)');
      const uIn = document.createElement('input');
      uIn.className = 'input';
      uIn.required = true;
      uIn.placeholder = 'otp_builder';
      uWrap.appendChild(uLbl);
      uWrap.appendChild(uIn);
      form.appendChild(uWrap);

      let dIn: HTMLInputElement | null = null;
      if (mode === 'register') {
        const dWrap = document.createElement('div');
        const dLbl = document.createElement('label');
        dLbl.className = 'field-label';
        dLbl.textContent = t('显示昵称', 'Display Name');
        dIn = document.createElement('input');
        dIn.className = 'input';
        dIn.placeholder = 'OTP Builder';
        dWrap.appendChild(dLbl);
        dWrap.appendChild(dIn);
        form.appendChild(dWrap);
      }

      const pWrap = document.createElement('div');
      const pLbl = document.createElement('label');
      pLbl.className = 'field-label';
      pLbl.textContent = t('密码 (至少 6 位)', 'Password (min 6 chars)');
      const pIn = document.createElement('input');
      pIn.type = 'password';
      pIn.className = 'input';
      pIn.required = true;
      pWrap.appendChild(pLbl);
      pWrap.appendChild(pIn);
      form.appendChild(pWrap);

      if (mode === 'login') {
        const demoRow = document.createElement('div');
        demoRow.style.fontSize = '12px';
        demoRow.style.color = 'var(--muted)';
        demoRow.textContent = t('本地体验快捷填入：', 'Quick fill local seed account: ');
        const fillFred = document.createElement('button');
        fillFred.type = 'button';
        fillFred.className = 'btn btn-sm';
        fillFred.style.marginLeft = '6px';
        fillFred.textContent = '@fred_otp (TL2)';
        fillFred.addEventListener('click', () => {
          uIn.value = 'fred_otp';
          pIn.value = 'beam-veteran-2026';
        });
        demoRow.appendChild(fillFred);
        form.appendChild(demoRow);
      }

      const actions = document.createElement('div');
      actions.style.display = 'flex';
      actions.style.justifyContent = 'space-between';
      actions.style.alignItems = 'center';
      actions.style.marginTop = '6px';

      const switchBtn = document.createElement('button');
      switchBtn.type = 'button';
      switchBtn.className = 'btn btn-ghost btn-sm';
      switchBtn.textContent = mode === 'login'
        ? t('没有账号？去注册 →', 'Need an account? Register →')
        : t('已有账号？去登录 →', 'Have an account? Sign in →');
      switchBtn.addEventListener('click', () => {
        mode = mode === 'login' ? 'register' : 'login';
        renderForm();
      });
      actions.appendChild(switchBtn);

      const subBtn = document.createElement('button');
      subBtn.type = 'submit';
      subBtn.className = 'btn btn-primary';
      subBtn.textContent = mode === 'login' ? t('登录', 'Sign In') : t('创建账号', 'Register');
      actions.appendChild(subBtn);
      form.appendChild(actions);

      form.addEventListener('submit', async (ev) => {
        ev.preventDefault();
        subBtn.disabled = true;
        try {
          const res = mode === 'login'
            ? await window.ForumApi.login(uIn.value.trim(), pIn.value)
            : await window.ForumApi.register(uIn.value.trim(), dIn ? dIn.value.trim() : '', pIn.value);
          state.user = res.user;
          closeModal();
          await refreshBootstrapQuiet();
          if (state.currentDetail) await loadTopicDetail(state.currentDetail.topic.id);
          notify(t(`欢迎回来，@${res.user.username}！`, `Welcome, @${res.user.username}!`), 'good');
        } catch (err) {
          notify(err instanceof Error ? err.message : String(err), 'error');
        } finally {
          subBtn.disabled = false;
        }
      });

      body.appendChild(form);
    };
    renderForm();
  }

  function openNewTopicModal(): void {
    if (!state.user) {
      openAuthModal('login');
      return;
    }
    const body = openModalShell(t('发起新话题', 'Create New Topic'));
    const form = document.createElement('form');
    form.className = 'form-grid';

    const row1 = document.createElement('div');
    row1.className = 'form-row-2';

    const catWrap = document.createElement('div');
    const catLbl = document.createElement('label');
    catLbl.className = 'field-label';
    catLbl.textContent = t('所属版块', 'Category');
    const catSel = document.createElement('select');
    catSel.className = 'select';
    for (const c of state.categories) {
      if (c.admin_only_topic && (!state.user || state.user.trust_rank < 3)) continue;
      const opt = document.createElement('option');
      opt.value = c.slug;
      opt.textContent = state.lang === 'zh' ? c.name_zh : c.name_en;
      if (c.slug === (state.categorySlug || 'help')) opt.selected = true;
      catSel.appendChild(opt);
    }
    catWrap.appendChild(catLbl);
    catWrap.appendChild(catSel);
    row1.appendChild(catWrap);

    const kindWrap = document.createElement('div');
    const kindLbl = document.createElement('label');
    kindLbl.className = 'field-label';
    kindLbl.textContent = t('帖子形态', 'Topic Kind');
    const kindSel = document.createElement('select');
    kindSel.className = 'select';
    const kinds: Array<[string, string]> = [
      ['question', t('问答求助 (可采纳答案)', 'Question (Solvable)')],
      ['discussion', t('技术讨论', 'Discussion')],
      ['showcase', t('生态库 / 作品展示', 'Library / Showcase')],
      ['rfc', t('语言 / 标准库 RFC 提案 (TL1+)', 'Proposal / RFC (TL1+)')],
      ['wiki', t('社区协作 Wiki (TL1+)', 'Collaborative Wiki (TL1+)')],
    ];
    if (state.user.trust_rank >= 3) {
      kinds.push(['release', t('官方版本发布', 'Official Release Note')]);
    }
    for (const [val, txt] of kinds) {
      const opt = document.createElement('option');
      opt.value = val;
      opt.textContent = txt;
      kindSel.appendChild(opt);
    }
    kindWrap.appendChild(kindLbl);
    kindWrap.appendChild(kindSel);
    row1.appendChild(kindWrap);
    form.appendChild(row1);

    const titleWrap = document.createElement('div');
    const titleLbl = document.createElement('label');
    titleLbl.className = 'field-label';
    titleLbl.textContent = t('标题 (4-80 字)', 'Title');
    const titleIn = document.createElement('input');
    titleIn.className = 'input';
    titleIn.required = true;
    titleIn.placeholder = t('清晰描述你的问题、提案或架构方案…', 'Summarize your question, RFC, or showcase…');
    titleWrap.appendChild(titleLbl);
    titleWrap.appendChild(titleIn);
    form.appendChild(titleWrap);

    const tagWrap = document.createElement('div');
    const tagLbl = document.createElement('label');
    tagLbl.className = 'field-label';
    tagLbl.textContent = t('标签 (逗号分隔，最多 5 个)', 'Tags (comma-separated, up to 5)');
    const tagIn = document.createElement('input');
    tagIn.className = 'input';
    tagIn.placeholder = 'otp, gen-server, ets';
    tagWrap.appendChild(tagLbl);
    tagWrap.appendChild(tagIn);
    form.appendChild(tagWrap);

    const editorBar = document.createElement('div');
    editorBar.style.display = 'flex';
    editorBar.style.justifyContent = 'space-between';
    editorBar.style.alignItems = 'center';
    const mdLbl = document.createElement('span');
    mdLbl.className = 'field-label';
    mdLbl.style.margin = '0';
    mdLbl.textContent = t('Markdown 正文（支持 ```cer 一键沙箱运行块）', 'Markdown Body (```cer blocks become runnable)');
    editorBar.appendChild(mdLbl);

    const mdIn = document.createElement('textarea');
    mdIn.className = 'textarea';
    mdIn.rows = 10;
    mdIn.required = true;

    const insBtn = document.createElement('button');
    insBtn.type = 'button';
    insBtn.className = 'btn btn-sm';
    insBtn.textContent = t('+ 插入最小复现 .cer 代码', '+ Insert .cer Repro');
    insBtn.addEventListener('click', () => {
      const sample = '```cer\nmodule main.\nexport [main/0].\n\nmain(): i64 ->\n    xs = [x * 2 || x <- [1, 2, 3, 4]],\n    len(xs) as? i64 ?? 0.\n```\n';
      mdIn.value = mdIn.value ? `${mdIn.value.trimEnd()}\n\n${sample}` : sample;
      mdIn.focus();
    });
    editorBar.appendChild(insBtn);
    form.appendChild(editorBar);
    form.appendChild(mdIn);

    const foot = document.createElement('div');
    foot.style.display = 'flex';
    foot.style.justifyContent = 'flex-end';
    foot.style.gap = '8px';

    const cancelBtn = document.createElement('button');
    cancelBtn.type = 'button';
    cancelBtn.className = 'btn';
    cancelBtn.textContent = t('取消', 'Cancel');
    cancelBtn.addEventListener('click', closeModal);
    foot.appendChild(cancelBtn);

    const pubBtn = document.createElement('button');
    pubBtn.type = 'submit';
    pubBtn.className = 'btn btn-primary';
    pubBtn.textContent = t('发布话题', 'Publish Topic');
    foot.appendChild(pubBtn);
    form.appendChild(foot);

    form.addEventListener('submit', async (ev) => {
      ev.preventDefault();
      pubBtn.disabled = true;
      try {
        const tags = tagIn.value
          .split(',')
          .map((s) => s.trim())
          .filter(Boolean);
        const kind = kindSel.value;
        const res = await window.ForumApi.createTopic({
          category_slug: catSel.value,
          kind,
          title: titleIn.value.trim(),
          body_md: mdIn.value.trim(),
          tags,
          is_wiki: kind === 'wiki',
          proposal_stage: kind === 'rfc' ? 'draft-rfc' : '',
        });
        closeModal();
        await refreshBootstrapQuiet();
        window.location.hash = `#/t/${res.topic.id}`;
        notify(t('新话题已发布！', 'Topic published!'), 'good');
      } catch (err) {
        notify(err instanceof Error ? err.message : String(err), 'error');
      } finally {
        pubBtn.disabled = false;
      }
    });

    body.appendChild(form);
  }

  function openEditPostModal(post: Post): void {
    const body = openModalShell(
      post.is_wiki_post
        ? t(`协同编辑社区 Wiki (当前 v${post.wiki_rev})`, `Edit Collaborative Wiki (v${post.wiki_rev})`)
        : t(`编辑 #${post.floor_no} 楼`, `Edit Floor #${post.floor_no}`)
    );
    const form = document.createElement('form');
    form.className = 'form-grid';

    const ta = document.createElement('textarea');
    ta.className = 'textarea';
    ta.rows = 12;
    ta.required = true;
    ta.value = post.body_md;
    form.appendChild(ta);

    let sumIn: HTMLInputElement | null = null;
    if (post.is_wiki_post) {
      const sWrap = document.createElement('div');
      const sLbl = document.createElement('label');
      sLbl.className = 'field-label';
      sLbl.textContent = t('本次修订说明 (记录至 Wiki 历史)', 'Revision Summary');
      sumIn = document.createElement('input');
      sumIn.className = 'input';
      sumIn.placeholder = t('补充代码示例或修正说明…', 'Added runnable example / clarified notes…');
      sWrap.appendChild(sLbl);
      sWrap.appendChild(sumIn);
      form.appendChild(sWrap);
    }

    const foot = document.createElement('div');
    foot.style.display = 'flex';
    foot.style.justifyContent = 'flex-end';
    foot.style.gap = '8px';

    const saveBtn = document.createElement('button');
    saveBtn.type = 'submit';
    saveBtn.className = 'btn btn-primary';
    saveBtn.textContent = t('保存修订', 'Save Changes');
    foot.appendChild(saveBtn);
    form.appendChild(foot);

    form.addEventListener('submit', async (ev) => {
      ev.preventDefault();
      saveBtn.disabled = true;
      try {
        const res = await window.ForumApi.editPost(post.id, ta.value.trim(), sumIn ? sumIn.value.trim() : '');
        closeModal();
        if (state.currentDetail) {
          const idx = state.currentDetail.posts.findIndex((p) => p.id === post.id);
          if (idx >= 0) state.currentDetail.posts[idx] = res.post;
          renderTopicDetailStage();
        }
        notify(t('修订已保存并落盘！', 'Changes saved!'), 'good');
      } catch (err) {
        notify(err instanceof Error ? err.message : String(err), 'error');
      } finally {
        saveBtn.disabled = false;
      }
    });

    body.appendChild(form);
  }

  async function openRevisionsModal(post: Post): Promise<void> {
    const body = openModalShell(t(`Wiki 修订历史 (共 ${post.wiki_rev} 版)`, `Wiki Revision History (${post.wiki_rev})`));
    try {
      const res = await window.ForumApi.getRevisions(post.id);
      const list = Array.isArray(res.revisions) ? res.revisions.slice().reverse() : [];
      if (list.length === 0) {
        const p = document.createElement('p');
        p.textContent = t('暂无历史修订记录。', 'No revisions recorded.');
        body.appendChild(p);
        return;
      }
      for (const rev of list) {
        const box = document.createElement('div');
        box.className = 'rev-item';
        const meta = document.createElement('div');
        meta.style.fontSize = '12.5px';
        meta.style.fontWeight = '600';
        meta.style.color = 'var(--accent)';
        meta.style.marginBottom = '4px';
        meta.textContent = `v${rev.rev} · @${rev.editor_username} · ${formatRelativeTime(rev.edited_ms)} — ${rev.summary}`;
        box.appendChild(meta);

        const pre = document.createElement('pre');
        pre.className = 'sandbox-console';
        pre.style.maxHeight = '160px';
        pre.style.overflowY = 'auto';
        pre.textContent = rev.body_md;
        box.appendChild(pre);
        body.appendChild(box);
      }
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), 'error');
    }
  }

  // Data Loading & Routing
  async function refreshBootstrapQuiet(): Promise<void> {
    const boot = await window.ForumApi.bootstrap();
    state.user = boot.user;
    window.ForumApi.setCsrfToken(boot.csrf_token || '');
    state.categories = boot.categories || [];
    state.topTags = boot.top_tags || [];
    state.leaders = boot.leaders || [];
    state.pulse = boot.pulse;
    renderAllSidebars();
  }

  async function refreshTopics(): Promise<void> {
    state.currentDetail = null;
    window.ForumWs.subscribeTopic(0);
    if (state.searchQuery.trim().length > 0) {
      const res = await window.ForumApi.searchTopics(state.searchQuery.trim(), 30);
      state.topics = res.topics || [];
    } else {
      const res = await window.ForumApi.listTopics({
        feed: state.feed,
        cat: state.categorySlug,
        tag: state.activeTag,
        limit: 30,
      });
      state.topics = res.topics || [];
    }
    renderAllSidebars();
    renderFeedStage();
  }

  async function loadTopicDetail(topicId: number): Promise<void> {
    try {
      const res = await window.ForumApi.getTopicDetail(topicId);
      state.currentDetail = res.detail;
      state.replyToFloor = null;
      window.ForumWs.subscribeTopic(topicId);
      renderAllSidebars();
      renderTopicDetailStage();

      if (state.user) {
        const floors = Math.min(30, res.detail.posts.length);
        try {
          const prog = await window.ForumApi.recordReadProgress(floors, 15);
          const prevRank = state.user.trust_rank;
          state.user = prog.user;
          renderAllSidebars();
          if (prog.user.trust_rank > prevRank) {
            notify(
              t('🎉 恭喜！你已自动晋升为 TL1 正式成员，解锁社区 Wiki 协同编辑与 RFC 提案！', '🎉 Promoted to TL1 Member! Wiki & RFC unlocked!'),
              'good'
            );
          }
        } catch {
          // Ignore background telemetry error.
        }
      }
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), 'error');
      window.location.hash = '#/';
    }
  }

  async function handleHashRoute(): Promise<void> {
    const hash = window.location.hash || '#/';
    const topicMatch = /^#\/t\/(\d+)/.exec(hash);
    if (topicMatch) {
      await loadTopicDetail(Number(topicMatch[1]));
      return;
    }

    const catMatch = /^#\/c\/([a-z0-9_-]+)/.exec(hash);
    if (catMatch) {
      state.categorySlug = catMatch[1];
      state.activeTag = '';
      await refreshTopics();
      return;
    }

    const tagMatch = /^#\/tag\/([^/?#]+)/.exec(hash);
    if (tagMatch) {
      state.activeTag = decodeURIComponent(tagMatch[1]);
      state.categorySlug = '';
      await refreshTopics();
      return;
    }

    state.categorySlug = '';
    state.activeTag = '';
    await refreshTopics();
  }

  function handleRealtimeSync(payload: {
    topic_id: number;
    seq: number;
    viewers: number;
    typing: string[];
    events: EventEnvelope[];
    liveWs: boolean;
  }): void {
    state.liveWs = payload.liveWs;
    if (payload.seq > state.pulse.wal_seq) {
      state.pulse.wal_seq = payload.seq;
    }
    if (!state.currentDetail) {
      state.pulse.online_viewers = Math.max(1, payload.viewers);
    }
    renderPulseAndHeader();

    if (state.currentDetail && payload.topic_id === state.currentDetail.topic.id) {
      state.currentDetail.viewers = payload.viewers;
      const vBadge = document.getElementById('topic-room-viewers');
      if (vBadge) {
        vBadge.textContent = `${Math.max(1, payload.viewers)} ${t('人正在阅读', 'viewing')}`;
      }
      const othersTyping = (payload.typing || []).filter((u) => !state.user || u !== state.user.username);
      const tBadge = document.getElementById('topic-room-typing');
      if (tBadge) {
        if (othersTyping.length > 0) {
          tBadge.textContent = `${othersTyping.join(', ')} ${t('正在输入…', 'typing…')}`;
          tBadge.classList.remove('hidden');
        } else {
          tBadge.classList.add('hidden');
        }
      }
    }

    for (const env of payload.events) {
      const ev = env.event || {};
      if (ev.TopicCreated) {
        state.pulse.total_topics += 1;
        if (!state.currentDetail) {
          state.pendingLiveTopics += 1;
          renderFeedStage();
        }
      } else if (ev.PostCreated) {
        const newPost = ev.PostCreated;
        state.pulse.total_posts += 1;
        if (state.currentDetail && state.currentDetail.topic.id === newPost.topic_id) {
          if (!state.currentDetail.posts.some((p) => p.id === newPost.id)) {
            state.currentDetail.posts.push(newPost);
            state.currentDetail.topic.reply_count += 1;
            renderTopicDetailStage();
          }
        }
      } else if (ev.PostEdited) {
        const edited = ev.PostEdited;
        if (state.currentDetail && state.currentDetail.topic.id === edited.topic_id) {
          const idx = state.currentDetail.posts.findIndex((p) => p.id === edited.id);
          if (idx >= 0) {
            state.currentDetail.posts[idx] = edited;
            renderTopicDetailStage();
          }
        }
      } else if (ev.PostLiked) {
        const lk = ev.PostLiked;
        if (state.currentDetail && state.currentDetail.topic.id === lk.topic_id) {
          const target = state.currentDetail.posts.find((p) => p.id === lk.post_id);
          if (target) {
            target.like_count = lk.like_count;
            renderTopicDetailStage();
          }
        }
      } else if (ev.TopicSolved) {
        const sv = ev.TopicSolved;
        if (state.currentDetail && state.currentDetail.topic.id === sv.topic_id) {
          state.currentDetail.topic.solution_post_id = sv.solution_post_id;
          renderTopicDetailStage();
        }
      }
    }
  }

  async function boot(): Promise<void> {
    window.CelSandboxDrawer.init({
      getLang: () => state.lang,
      onQuoteToReply: (code) => insertIntoReplyBox(code),
      notify,
    });

    const langBtn = el('btn-lang');
    if (langBtn) {
      langBtn.addEventListener('click', () => {
        state.lang = state.lang === 'zh' ? 'en' : 'zh';
        renderAllSidebars();
        if (state.currentDetail) renderTopicDetailStage();
        else renderFeedStage();
      });
    }

    const newBtn = el('btn-new-topic');
    if (newBtn) newBtn.addEventListener('click', openNewTopicModal);

    const modalBackdrop = el('modal-backdrop');
    if (modalBackdrop) {
      modalBackdrop.addEventListener('click', (ev) => {
        if (ev.target === modalBackdrop) closeModal();
      });
    }

    const searchInput = el<HTMLInputElement>('search-input');
    if (searchInput) {
      searchInput.addEventListener('input', () => {
        if (searchTimer !== null) clearTimeout(searchTimer);
        searchTimer = window.setTimeout(() => {
          state.searchQuery = searchInput.value.trim();
          void refreshTopics();
        }, 160);
      });
    }

    document.addEventListener('keydown', (ev: KeyboardEvent) => {
      if (ev.key === '/' && document.activeElement !== searchInput) {
        const tag = (document.activeElement as HTMLElement | null)?.tagName || '';
        if (tag !== 'INPUT' && tag !== 'TEXTAREA' && tag !== 'SELECT') {
          ev.preventDefault();
          searchInput?.focus();
        }
      } else if (ev.key === 'Escape') {
        closeModal();
        window.CelSandboxDrawer.close();
      }
    });

    window.addEventListener('hashchange', () => {
      void handleHashRoute();
    });

    try {
      await refreshBootstrapQuiet();
      window.ForumWs.connect(state.pulse.ws_url, state.pulse.wal_seq, {
        onSync: handleRealtimeSync,
      });
      await handleHashRoute();

      if (readHeartbeatTimer !== null) clearInterval(readHeartbeatTimer);
      readHeartbeatTimer = window.setInterval(async () => {
        if (state.user && state.currentDetail && !document.hidden) {
          try {
            const floors = Math.min(30, state.currentDetail.posts.length);
            const prog = await window.ForumApi.recordReadProgress(floors, 20);
            state.user = prog.user;
            renderSidebars();
          } catch {}
        }
      }, 20000);
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), 'error');
    }
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', () => { void boot(); });
  } else {
    void boot();
  }
})();
