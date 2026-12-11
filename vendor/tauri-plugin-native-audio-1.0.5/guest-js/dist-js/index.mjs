import { addPluginListener, invoke } from '@tauri-apps/api/core';

const PLUGIN_NAME = 'native-audio';
const STATE_EVENT = 'native_audio_state';
const QUEUE_ITEM_EVENT = 'native_audio_queue_item';
const QUEUE_ENDED_EVENT = 'native_audio_queue_ended';

const call = async (command, payload) => {
  return await invoke(`plugin:${PLUGIN_NAME}|${command}`, payload);
};

export const initialize = async () => await call('initialize');
export const setSource = async (payload) => await call('set_source', payload);
export const play = async () => await call('play');
export const pause = async () => await call('pause');
export const seekTo = async (position) => await call('seek_to', { position });
export const setRate = async (rate) => await call('set_rate', { rate });
export const getState = async () => await call('get_state');
export const getProgressCheckpoint = async () => await call('get_progress_checkpoint');
export const clearProgressCheckpoint = async () => await call('clear_progress_checkpoint');
export const dispose = async () => await call('dispose');

// Lorelei fork 1.1.0 — native playback queue of short segment files (Android only).
export const setQueue = async (payload) => await call('set_queue', payload);
export const appendToQueue = async (payload) => await call('append_to_queue', payload);
export const skipTo = async (payload) => await call('skip_to', payload);
export const getQueueState = async () => await call('get_queue_state');

export const addStateListener = async (handler) => await addPluginListener(PLUGIN_NAME, STATE_EVENT, handler);
export const addQueueItemChangedListener = async (handler) => await addPluginListener(PLUGIN_NAME, QUEUE_ITEM_EVENT, handler);
export const addQueueEndedListener = async (handler) => await addPluginListener(PLUGIN_NAME, QUEUE_ENDED_EVENT, handler);
