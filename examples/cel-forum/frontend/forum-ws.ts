(() => {
  let socket: WebSocket | null = null;
  let wsEndpoint = '';
  let activeTopicId = 0;
  let cursorSeq = 0;
  let wsReady = false;
  let stopped = false;
  let syncTimer: number | null = null;
  let fallbackTimer: number | null = null;
  let reconnectTimer: number | null = null;
  let lastTypingSentMs = 0;

  let onSyncHandler: ((payload: {
    topic_id: number;
    seq: number;
    viewers: number;
    typing: string[];
    events: EventEnvelope[];
    liveWs: boolean;
  }) => void) | null = null;

  function clearTimers(): void {
    if (syncTimer !== null) { clearInterval(syncTimer); syncTimer = null; }
    if (fallbackTimer !== null) { clearInterval(fallbackTimer); fallbackTimer = null; }
    if (reconnectTimer !== null) { clearTimeout(reconnectTimer); reconnectTimer = null; }
  }

  function sendFrame(frame: Record<string, unknown>): void {
    if (socket && wsReady && socket.readyState === WebSocket.OPEN) {
      try {
        socket.send(JSON.stringify(frame));
      } catch {
        // Fallback loop will take over on close.
      }
    }
  }

  function startFallbackPolling(): void {
    if (fallbackTimer !== null || stopped) return;
    fallbackTimer = window.setInterval(async () => {
      if (wsReady || stopped) return;
      try {
        const res = await window.ForumApi.pollEvents(cursorSeq, activeTopicId);
        const events = Array.isArray(res.events) ? res.events : [];
        for (const ev of events) {
          if (ev.seq > cursorSeq) cursorSeq = ev.seq;
        }
        if (onSyncHandler) {
          onSyncHandler({
            topic_id: activeTopicId,
            seq: cursorSeq,
            viewers: 1,
            typing: [],
            events,
            liveWs: false,
          });
        }
      } catch {
        // Ignore transient network blips during fallback polling.
      }
    }, 4500);
  }

  function openSocket(): void {
    if (stopped || !wsEndpoint || typeof WebSocket === 'undefined') {
      startFallbackPolling();
      return;
    }

    try {
      socket = new WebSocket(wsEndpoint);
    } catch {
      wsReady = false;
      startFallbackPolling();
      return;
    }

    socket.addEventListener('open', () => {
      wsReady = true;
      sendFrame({ op: 'sub', topic_id: activeTopicId, since: cursorSeq });
      if (syncTimer !== null) clearInterval(syncTimer);
      syncTimer = window.setInterval(() => {
        sendFrame({ op: 'sync', topic_id: activeTopicId, since: cursorSeq });
      }, 3200);
    });

    socket.addEventListener('message', (ev: MessageEvent) => {
      try {
        const msg = JSON.parse(String(ev.data || '{}'));
        if (msg && msg.ev === 'sync') {
          const nextSeq = typeof msg.seq === 'number' ? msg.seq : cursorSeq;
          if (nextSeq > cursorSeq) cursorSeq = nextSeq;
          const events: EventEnvelope[] = Array.isArray(msg.events) ? msg.events : [];
          for (const item of events) {
            if (item.seq > cursorSeq) cursorSeq = item.seq;
          }
          if (onSyncHandler) {
            onSyncHandler({
              topic_id: typeof msg.topic_id === 'number' ? msg.topic_id : activeTopicId,
              seq: cursorSeq,
              viewers: typeof msg.viewers === 'number' ? msg.viewers : 1,
              typing: Array.isArray(msg.typing) ? msg.typing : [],
              events,
              liveWs: true,
            });
          }
        }
      } catch {
        // Ignore malformed frame.
      }
    });

    const handleClose = () => {
      wsReady = false;
      if (syncTimer !== null) { clearInterval(syncTimer); syncTimer = null; }
      if (!stopped) {
        startFallbackPolling();
        if (reconnectTimer === null) {
          reconnectTimer = window.setTimeout(() => {
            reconnectTimer = null;
            openSocket();
          }, 4000);
        }
      }
    };

    socket.addEventListener('close', handleClose);
    socket.addEventListener('error', handleClose);
  }

  function connect(
    wsUrl: string,
    initialSeq: number,
    handlers: {
      onSync: (payload: {
        topic_id: number;
        seq: number;
        viewers: number;
        typing: string[];
        events: EventEnvelope[];
        liveWs: boolean;
      }) => void;
    }
  ): void {
    disconnect();
    stopped = false;
    wsEndpoint = (wsUrl || '').trim();
    cursorSeq = initialSeq || 0;
    onSyncHandler = handlers.onSync;
    openSocket();
  }

  function subscribeTopic(topicId: number): void {
    activeTopicId = topicId || 0;
    if (wsReady) {
      sendFrame({ op: 'sub', topic_id: activeTopicId, since: cursorSeq });
    }
  }

  function sendTyping(topicId: number, username: string): void {
    if (!topicId || !username) return;
    const now = Date.now();
    if (now - lastTypingSentMs < 2200) return;
    lastTypingSentMs = now;
    if (wsReady) {
      sendFrame({ op: 'typing', topic_id: topicId, username, since: cursorSeq });
    }
  }

  function isConnected(): boolean {
    return wsReady;
  }

  function disconnect(): void {
    stopped = true;
    wsReady = false;
    clearTimers();
    if (socket) {
      try { socket.close(); } catch {}
      socket = null;
    }
  }

  window.ForumWs = {
    connect,
    subscribeTopic,
    sendTyping,
    isConnected,
    disconnect,
  };
})();
