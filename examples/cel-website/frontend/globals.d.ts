type SiteLanguage = 'zh' | 'en';
type ExecutionMode = 'program' | 'snippet';
type BilingualText = Record<SiteLanguage, string>;
interface ApiHelp {
  description: BilingualText;
  example?: { source: string; execution: 'online' | 'local'; note?: BilingualText; previousDefault?: string };
}

interface ReadingEntry {
  id: string;
  group: 'guides' | 'design' | 'performance';
  title: Record<SiteLanguage, string>;
  summary: Record<SiteLanguage, string>;
  sources: { key: string; label: Record<SiteLanguage, string> }[];
}

interface EditorOptions {
  environment?: 'online' | 'local';
  note?: BilingualText;
  previousDefault?: string;
  id?: string;
  title?: string;
  titles?: Partial<Record<SiteLanguage, string>>;
  filename?: string;
  mode?: ExecutionMode;
}

interface CelFxHub {
  acquire(): Worker | null;
  nextId(): number;
  onDelivered(id: number, callback: () => void): () => void;
}

interface Window {
  CEL_RUNNER_URL?: string;
  CelCode?: (source: string) => string;
  CelReading: ReadingEntry[];
  CelPerformanceReading: ReadingEntry[];
  CelStdlib: Record<string, Record<string, string>>;
  CelGuide: { render(view: { lang: SiteLanguage; path: string; root: HTMLElement }): void };
  CelFx?: CelFxHub;
  CelEditor: {
    __stub?: boolean;
    open(source?: string, options?: EditorOptions): void;
    setLanguage(lang: SiteLanguage): void;
  };
}
