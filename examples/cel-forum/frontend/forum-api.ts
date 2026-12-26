(() => {
  let csrfToken = '';

  function setCsrfToken(token: string): void {
    csrfToken = token || '';
  }

  function getCsrfToken(): string {
    return csrfToken;
  }

  async function requestJson<T>(method: string, url: string, body?: unknown): Promise<T> {
    const headers: Record<string, string> = {
      Accept: 'application/json',
    };
    if (body !== undefined) {
      headers['Content-Type'] = 'application/json';
    }
    if (method !== 'GET' && method !== 'HEAD' && csrfToken) {
      headers['X-CSRF-Token'] = csrfToken;
    }

    const resp = await fetch(url, {
      method,
      headers,
      credentials: 'same-origin',
      body: body !== undefined ? JSON.stringify(body) : undefined,
    });

    const text = await resp.text();
    let parsed: any = null;
    try {
      parsed = text ? JSON.parse(text) : {};
    } catch {
      throw new Error(`HTTP ${resp.status}: non-JSON response`);
    }

    if (!resp.ok && url !== '/api/v1/sandbox/run') {
      const msg = parsed?.error?.message || parsed?.message || `HTTP ${resp.status}`;
      throw new Error(msg);
    }
    return parsed as T;
  }

  window.ForumApi = {
    setCsrfToken,
    getCsrfToken,
    bootstrap() {
      return requestJson<BootstrapResponse>('GET', '/api/v1/bootstrap');
    },
    pulse() {
      return requestJson<{ ok: boolean; pulse: RuntimePulse }>('GET', '/api/v1/runtime/pulse');
    },
    listTopics(params) {
      const qs = new URLSearchParams();
      if (params.feed) qs.set('feed', params.feed);
      if (params.cat) qs.set('cat', params.cat);
      if (params.tag) qs.set('tag', params.tag);
      if (params.limit) qs.set('limit', String(params.limit));
      const suffix = qs.toString();
      return requestJson<{ ok: boolean; topics: Topic[] }>('GET', `/api/v1/topics${suffix ? '?' + suffix : ''}`);
    },
    searchTopics(q, limit = 20) {
      const qs = new URLSearchParams({ q, limit: String(limit) });
      return requestJson<{ ok: boolean; topics: Topic[] }>('GET', `/api/v1/search?${qs.toString()}`);
    },
    getTopicDetail(topicId) {
      return requestJson<{ ok: boolean; detail: TopicDetailView }>('GET', `/api/v1/topics/${topicId}`);
    },
    async register(username, displayName, password) {
      const res = await requestJson<{ ok: boolean; user: UserPublic; csrf_token: string }>(
        'POST',
        '/api/v1/auth/register',
        { username, display_name: displayName, password }
      );
      setCsrfToken(res.csrf_token);
      return res;
    },
    async login(username, password) {
      const res = await requestJson<{ ok: boolean; user: UserPublic; csrf_token: string }>(
        'POST',
        '/api/v1/auth/login',
        { username, password }
      );
      setCsrfToken(res.csrf_token);
      return res;
    },
    async logout() {
      const res = await requestJson<{ ok: boolean }>('POST', '/api/v1/auth/logout', {});
      setCsrfToken('');
      return res;
    },
    createTopic(payload) {
      return requestJson<{ ok: boolean; topic: Topic; post: Post }>('POST', '/api/v1/topics', payload);
    },
    createPost(topicId, bodyMd, replyToFloor) {
      return requestJson<{ ok: boolean; post: Post }>(
        'POST',
        `/api/v1/topics/${topicId}/posts`,
        { body_md: bodyMd, reply_to_floor: replyToFloor ?? 0 }
      );
    },
    editPost(postId, bodyMd, summary) {
      return requestJson<{ ok: boolean; post: Post }>(
        'PUT',
        `/api/v1/posts/${postId}`,
        { body_md: bodyMd, summary }
      );
    },
    toggleLike(postId) {
      return requestJson<{ ok: boolean; like_count: number; liked: boolean }>(
        'POST',
        `/api/v1/posts/${postId}/like`,
        {}
      );
    },
    markSolved(topicId, postId) {
      return requestJson<{ ok: boolean; topic: Topic }>(
        'POST',
        `/api/v1/topics/${topicId}/solve`,
        { post_id: postId ?? 0 }
      );
    },
    getRevisions(postId) {
      return requestJson<{ ok: boolean; revisions: WikiRevision[] }>('GET', `/api/v1/posts/${postId}/revisions`);
    },
    recordReadProgress(readFloors, deltaSec) {
      return requestJson<{ ok: boolean; user: UserPublic }>(
        'POST',
        '/api/v1/telemetry/read',
        { read_floors: readFloors, delta_sec: deltaSec }
      );
    },
    pollEvents(sinceSeq, topicId) {
      const qs = new URLSearchParams({ since: String(sinceSeq), topic_id: String(topicId) });
      return requestJson<{ ok: boolean; events: EventEnvelope[] }>('GET', `/api/v1/events/poll?${qs.toString()}`);
    },
    runSandbox(mode, source) {
      return requestJson<SandboxRunReport>('POST', '/api/v1/sandbox/run', { mode, source });
    },
  };
})();
