export type NativeAudioStatus = 'idle' | 'loading' | 'playing' | 'ended' | 'error';

export type NativeAudioState = {
  status: NativeAudioStatus;
  currentTime: number;
  duration: number;
  isPlaying: boolean;
  buffering: boolean;
  rate: number;
  error?: string;
};

export type NativeAudioSetSourcePayload = {
  src: string;
  id?: number;
  title?: string;
  artist?: string;
  artworkUrl?: string;
};

export type NativeAudioProgressCheckpoint = {
  id: number;
  currentTime: number;
  updatedAtMs: number;
  status?: 'idle' | 'loading' | 'playing' | 'ended' | 'error';
  /** Lorelei fork: the queued segment this checkpoint belongs to. */
  itemId?: string;
  itemIndex?: number;
};

export type NativeAudioQueueItem = {
  id: string;
  /** Local file path, file:// URL, content:// URI or http(s) URL. */
  src: string;
  title?: string;
  artist?: string;
  artworkUrl?: string;
  duration?: number;
};

export type NativeAudioSetQueuePayload = {
  items: NativeAudioQueueItem[];
  /** 0-based index of the segment to start on. Defaults to 0. */
  startIndex?: number;
  /** Seconds into that segment. Defaults to 0. */
  startPosition?: number;
  /** Book title — the notification title stays on this for the whole queue. */
  title?: string;
  /** Chapter or author — the notification's second line. */
  artist?: string;
  artworkUrl?: string;
};

export type NativeAudioAppendQueuePayload = {
  items: NativeAudioQueueItem[];
};

export type NativeAudioSkipToPayload = {
  index: number;
  position?: number;
};

export type NativeAudioQueueState = {
  index: number;
  id?: string;
  position: number;
  duration: number;
  isPlaying: boolean;
  speed: number;
  queueLength: number;
};

export type NativeAudioQueueItemEvent = {
  index: number;
  id?: string;
  reason: 'repeat' | 'auto' | 'seek' | 'playlist' | 'unknown';
};

export type NativeAudioQueueEndedEvent = {
  index: number;
  id?: string;
};

export declare const initialize: () => Promise<NativeAudioState>;
export declare const setSource: (payload: NativeAudioSetSourcePayload) => Promise<NativeAudioState>;
export declare const play: () => Promise<NativeAudioState>;
export declare const pause: () => Promise<NativeAudioState>;
export declare const seekTo: (position: number) => Promise<NativeAudioState>;
export declare const setRate: (rate: number) => Promise<NativeAudioState>;
export declare const getState: () => Promise<NativeAudioState>;
export declare const getProgressCheckpoint: () => Promise<NativeAudioProgressCheckpoint | null>;
export declare const clearProgressCheckpoint: () => Promise<void>;
export declare const dispose: () => Promise<void>;
export declare const setQueue: (payload: NativeAudioSetQueuePayload) => Promise<NativeAudioQueueState>;
export declare const appendToQueue: (payload: NativeAudioAppendQueuePayload) => Promise<NativeAudioQueueState>;
export declare const skipTo: (payload: NativeAudioSkipToPayload) => Promise<NativeAudioQueueState>;
export declare const getQueueState: () => Promise<NativeAudioQueueState>;
export declare const addStateListener: (handler: (state: NativeAudioState) => void) => Promise<() => void>;
export declare const addQueueItemChangedListener: (
  handler: (event: NativeAudioQueueItemEvent) => void,
) => Promise<() => void>;
export declare const addQueueEndedListener: (handler: (event: NativeAudioQueueEndedEvent) => void) => Promise<() => void>;
