/// <reference types="vite/client" />

interface ImportMetaEnv {
  readonly BASE_URL: string;
}

interface ImportMeta {
  readonly env: ImportMetaEnv;
  glob: (
    pattern: string | string[],
    options?: {
      eager?: boolean;
      query?: string;
      import?: string;
      as?: string;
    }
  ) => Record<string, unknown>;
}
