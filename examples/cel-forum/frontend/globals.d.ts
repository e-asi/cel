type TrustLevel = 'TL0Newcomer' | 'TL1Member' | 'TL2Regular' | 'Admin';
type TopicKind = 'Discussion' | 'Question' | 'ProposalRfc' | 'ReleaseNote' | 'Showcase' | 'Wiki';
type ProposalStage = 'Idea' | 'DraftRfc' | 'FinalComment' | 'Implemented';

interface ReleaseMeta {
  version: string;
  git_tag: string;
  release_date: string;
  tracking_ids: string[];
}

interface CategoryInfo {
  slug: string;
  name_zh: string;
  name_en: string;
  desc_zh: string;
  desc_en: string;
  color_hex: string;
  admin_only_topic: boolean;
  topic_count: number;
}

interface UserPublic {
  id: number;
  username: string;
  display_name: string;
  bio: string;
  avatar_hue: number;
  trust_level: TrustLevel;
  trust_rank: number;
  topics_entered: number;
  posts_read: number;
  read_seconds: number;
  likes_received: number;
  solutions_count: number;
  posts_created: number;
  created_ms: number;
}

interface Topic {
  id: number;
  category_slug: string;
  kind: TopicKind;
  title: string;
  excerpt: string;
  author_id: number;
  author_username: string;
  author_hue: number;
  tags: string[];
  is_pinned: boolean;
  is_locked: boolean;
  is_wiki: boolean;
  has_runnable_cer: boolean;
  proposal_stage: ProposalStage | null;
  release_meta: ReleaseMeta | null;
  solution_post_id: number | null;
  first_post_id: number;
  reply_count: number;
  like_count: number;
  view_count: number;
  created_ms: number;
  bumped_ms: number;
}

interface Post {
  id: number;
  topic_id: number;
  floor_no: number;
  author_id: number;
  author_username: string;
  author_hue: number;
  author_trust: TrustLevel;
  reply_to_floor: number | null;
  body_md: string;
  has_runnable_cer: boolean;
  like_count: number;
  is_wiki_post: boolean;
  wiki_rev: number;
  created_ms: number;
  updated_ms: number;
}

interface WikiRevision {
  rev: number;
  editor_id: number;
  editor_username: string;
  summary: string;
  body_md: string;
  edited_ms: number;
}

interface PostLikedPayload {
  topic_id: number;
  post_id: number;
  like_count: number;
  liked: boolean;
}

interface TopicSolvedPayload {
  topic_id: number;
  solution_post_id: number | null;
}

interface TrustPromotedPayload {
  user_id: number;
  username: string;
  trust_level: TrustLevel;
}

interface ForumEventMap {
  TopicCreated?: Topic;
  PostCreated?: Post;
  PostEdited?: Post;
  PostLiked?: PostLikedPayload;
  TopicSolved?: TopicSolvedPayload;
  TrustPromoted?: TrustPromotedPayload;
}

interface EventEnvelope {
  seq: number;
  topic_id: number;
  ts_ms: number;
  event: ForumEventMap;
}

interface RuntimePulse {
  wal_seq: number;
  total_topics: number;
  total_posts: number;
  total_users: number;
  shared_table_bytes: number;
  online_viewers: number;
  ws_url: string;
  sandbox_enabled: boolean;
}

interface TagCount {
  tag: string;
  count: number;
}

interface LeaderEntry {
  user_id: number;
  username: string;
  display_name: string;
  avatar_hue: number;
  trust_level: TrustLevel;
  score: number;
  solutions_count: number;
  likes_received: number;
}

interface TopicDetailView {
  topic: Topic;
  posts: Post[];
  liked_post_ids: number[];
  viewers: number;
  typing_users: string[];
}

interface BootstrapResponse {
  ok: boolean;
  user: UserPublic | null;
  csrf_token: string;
  categories: CategoryInfo[];
  top_tags: TagCount[];
  leaders: LeaderEntry[];
  pulse: RuntimePulse;
}

interface SandboxDiagnostic {
  stage?: string;
  code?: string;
  message: string;
  line?: number;
  column?: number;
}

interface SandboxRunReport {
  ok: boolean;
  stdout?: string;
  result?: { type: string; value: unknown } | null;
  resultType?: string;
  diagnostics?: SandboxDiagnostic[];
  stats?: {
    fuelUsed?: number;
    steps?: number;
    peakLogicalMemoryBytes?: number;
    backend?: string;
  };
}

interface Window {
  CelCode: {
    escapeHtml(raw: string): string;
    highlightHtml(source: string): string;
    detectSandboxMode(source: string): 'program' | 'snippet';
  };
  ForumMarkdown: {
    renderInto(
      container: HTMLElement,
      markdown: string,
      opts: {
        lang: 'zh' | 'en';
        sandboxEnabled: boolean;
        onRunCode?: (source: string) => void;
      }
    ): void;
  };
  CelSandboxDrawer: {
    init(opts: {
      getLang: () => 'zh' | 'en';
      onQuoteToReply: (source: string) => void;
      notify: (msg: string, kind?: 'info' | 'good' | 'error') => void;
    }): void;
    openWithCode(source: string): void;
    close(): void;
  };
  ForumApi: {
    setCsrfToken(token: string): void;
    getCsrfToken(): string;
    bootstrap(): Promise<BootstrapResponse>;
    pulse(): Promise<{ ok: boolean; pulse: RuntimePulse }>;
    listTopics(params: { feed?: string; cat?: string; tag?: string; limit?: number }): Promise<{ ok: boolean; topics: Topic[] }>;
    searchTopics(q: string, limit?: number): Promise<{ ok: boolean; topics: Topic[] }>;
    getTopicDetail(topicId: number): Promise<{ ok: boolean; detail: TopicDetailView }>;
    register(username: string, displayName: string, password: string): Promise<{ ok: boolean; user: UserPublic; csrf_token: string }>;
    login(username: string, password: string): Promise<{ ok: boolean; user: UserPublic; csrf_token: string }>;
    logout(): Promise<{ ok: boolean }>;
    createTopic(payload: {
      category_slug: string;
      kind: string;
      title: string;
      body_md: string;
      tags: string[];
      is_wiki: boolean;
      proposal_stage?: string;
      release_version?: string;
      release_git_tag?: string;
    }): Promise<{ ok: boolean; topic: Topic; post: Post }>;
    createPost(topicId: number, bodyMd: string, replyToFloor: number | null): Promise<{ ok: boolean; post: Post }>;
    editPost(postId: number, bodyMd: string, summary: string): Promise<{ ok: boolean; post: Post }>;
    toggleLike(postId: number): Promise<{ ok: boolean; like_count: number; liked: boolean }>;
    markSolved(topicId: number, postId: number | null): Promise<{ ok: boolean; topic: Topic }>;
    getRevisions(postId: number): Promise<{ ok: boolean; revisions: WikiRevision[] }>;
    recordReadProgress(readFloors: number, deltaSec: number): Promise<{ ok: boolean; user: UserPublic }>;
    pollEvents(sinceSeq: number, topicId: number): Promise<{ ok: boolean; events: EventEnvelope[] }>;
    runSandbox(mode: 'program' | 'snippet', source: string): Promise<SandboxRunReport>;
  };
  ForumWs: {
    connect(wsUrl: string, initialSeq: number, handlers: {
      onSync: (payload: {
        topic_id: number;
        seq: number;
        viewers: number;
        typing: string[];
        events: EventEnvelope[];
        liveWs: boolean;
      }) => void;
    }): void;
    subscribeTopic(topicId: number): void;
    sendTyping(topicId: number, username: string): void;
    isConnected(): boolean;
    disconnect(): void;
  };
}
