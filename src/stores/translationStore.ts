import { create } from 'zustand';
import { invoke } from '../platform/client';
import { runSettingsSave } from '../utils/resetAllGate';
import type {
  CharacterDictionaryReview,
  Paragraph,
} from '../types';

const isParagraphComplete = (paragraph?: Paragraph): boolean =>
  Boolean(paragraph?.isSpacer || paragraph?.translated?.trim());

// One queue for every mount of the settings screen, so that writes keep the click order.
let prefetchSave: Promise<void> = Promise.resolve();

interface ChapterMeta {
  site: string;
  novelId: string;
  novelTitle: string | null;
  chapterNumber: number;
  episodeId?: string;
  contentHash: string;
  title: string;
  subtitle: string;
  prevUrl: string | null;
  nextUrl: string | null;
  sourceUrl: string;
  // The load that put this chapter on screen. See `chapterLoadId`.
  loadId?: number;
}

interface TranslationState {
  currentUrl: string;
  setUrl: (url: string) => void;

  chapter: ChapterMeta | null;
  translatedTitle?: string;
  translatedSubtitle?: string;

  paragraphIds: string[];
  paragraphById: Record<string, Paragraph>;
  translatedCount: number;

  isTranslating: boolean;
  setIsTranslating: (v: boolean) => void;

  // An interactive translation is being prepared and its request is not sent yet.
  // The backend has no job to stop then, so a Stop is recorded here.
  translationUnsent: boolean;
  stopBeforeSend: boolean;
  beginUnsentTranslation: () => void;
  cancelUnsentTranslation: () => boolean;
  // Ends the unsent state and returns whether Stop was pressed in it.
  takeUnsentStop: () => boolean;

  failedParagraphIndices: number[];
  setFailedParagraphIndices: (indices: number[]) => void;
  clearFailedParagraphIndices: () => void;

  // Identity of the active chapter load. It changes as soon as a navigation starts.
  chapterLoadId: number;
  beginChapterLoad: () => number;
  // The last load that asked for a next chapter prefetch.
  prefetchRequestedLoadId: number;

  // The last prefetch setting selected in this session. It wins over the stored value,
  // which can be old while a write is pending.
  prefetchChoice: boolean | null;
  // True when the last write of that selection failed, so the stored value can be
  // another one. No prefetch is requested until a write succeeds.
  prefetchUnsaved: boolean;
  // `resetRevision` is the revision of the settings snapshot the selection was made on.
  choosePrefetch: (enabled: boolean, resetRevision?: string) => Promise<void>;

  pendingCharacterDictionaryReview: CharacterDictionaryReview | null;
  setPendingCharacterDictionaryReview: (review: CharacterDictionaryReview | null) => void;

  setChapterContent: (content: {
    site: string;
    novel_id: string;
    novel_title?: string | null;
    chapter_number?: number;
    episode_id?: string;
    content_hash: string;
    title: string;
    subtitle: string;
    paragraphs: Paragraph[];
    prev_url: string | null;
    next_url: string | null;
    source_url: string;
    load_id?: number;
    translatedTitle?: string;
    translatedSubtitle?: string;
  } | null) => void;

  updateTitleTranslation: (title?: string, subtitle?: string) => void;
  updateParagraphTranslation: (id: string, text: string) => void;
  updateAllTranslations: (translations: string[]) => void;

  getChapterContent: () => {
    site: string;
    novel_id: string;
    novel_title: string | null;
    chapter_number: number;
    episode_id?: string;
    content_hash: string;
    title: string;
    subtitle: string;
    translatedTitle?: string;
    translatedSubtitle?: string;
    paragraphs: Paragraph[];
    prev_url: string | null;
    next_url: string | null;
    source_url: string;
  } | null;
}

export const useTranslationStore = create<TranslationState>((set, get) => ({
  currentUrl: '',
  setUrl: (url) => set({ currentUrl: url }),

  chapter: null,
  translatedTitle: undefined,
  translatedSubtitle: undefined,

  paragraphIds: [],
  paragraphById: {},
  translatedCount: 0,

  isTranslating: false,
  setIsTranslating: (v) => set(v
    ? { isTranslating: true }
    : { isTranslating: false, translationUnsent: false, stopBeforeSend: false }),

  translationUnsent: false,
  stopBeforeSend: false,
  beginUnsentTranslation: () =>
    set({ isTranslating: true, translationUnsent: true, stopBeforeSend: false }),
  cancelUnsentTranslation: () => {
    if (!get().translationUnsent) return false;
    set({ stopBeforeSend: true });
    return true;
  },
  takeUnsentStop: () => {
    const { stopBeforeSend } = get();
    set({ translationUnsent: false, stopBeforeSend: false });
    return stopBeforeSend;
  },

  failedParagraphIndices: [],
  setFailedParagraphIndices: (indices) => set({ failedParagraphIndices: indices }),
  clearFailedParagraphIndices: () => set({ failedParagraphIndices: [] }),

  chapterLoadId: 0,
  beginChapterLoad: () => {
    const chapterLoadId = get().chapterLoadId + 1;
    set({ chapterLoadId });
    return chapterLoadId;
  },
  prefetchRequestedLoadId: 0,

  prefetchChoice: null,
  prefetchUnsaved: false,
  choosePrefetch: (enabled, resetRevision) => {
    set({ prefetchChoice: enabled });
    const save = async () => {
      try {
        await invoke<void>('set_setting', {
          key: 'prefetch_next_chapter_enabled',
          value: enabled ? 'true' : 'false',
          resetRevision,
        });
        // The writes run in the order of the clicks, so the last result is the current one.
        set({ prefetchUnsaved: false });
      } catch (error) {
        console.error('Failed to save settings:', error);
        set({ prefetchUnsaved: true });
      }
    };
    prefetchSave = prefetchSave.then(() => runSettingsSave('prefetch', save));
    return prefetchSave;
  },

  pendingCharacterDictionaryReview: null,
  setPendingCharacterDictionaryReview: (review) => set({ pendingCharacterDictionaryReview: review }),

  setChapterContent: (content) => {
    if (!content) {
      set({
        chapter: null,
        isTranslating: false,
        translatedTitle: undefined,
        translatedSubtitle: undefined,
        paragraphIds: [],
        paragraphById: {},
        translatedCount: 0,
        failedParagraphIndices: [],
        pendingCharacterDictionaryReview: null,
      });
      return;
    }

    const ids: string[] = [];
    const byId: Record<string, Paragraph> = {};
    let count = 0;

    for (const p of content.paragraphs) {
      ids.push(p.id);
      byId[p.id] = p;
      if (isParagraphComplete(p)) count++;
    }

    set({
      chapter: {
        site: content.site,
        novelId: content.novel_id,
        novelTitle: content.novel_title ?? null,
        chapterNumber: content.chapter_number ?? 0,
        episodeId: content.episode_id,
        contentHash: content.content_hash,
        title: content.title,
        subtitle: content.subtitle,
        prevUrl: content.prev_url,
        nextUrl: content.next_url,
        sourceUrl: content.source_url,
        loadId: content.load_id,
      },
      isTranslating: false,
      translatedTitle: content.translatedTitle,
      translatedSubtitle: content.translatedSubtitle,
      paragraphIds: ids,
      paragraphById: byId,
      translatedCount: count,
      failedParagraphIndices: [],
      pendingCharacterDictionaryReview: null,
    });
  },

  updateTitleTranslation: (title, subtitle) =>
    set(() => ({
      ...(title !== undefined && { translatedTitle: title }),
      ...(subtitle !== undefined && { translatedSubtitle: subtitle }),
    })),

  updateParagraphTranslation: (id, text) =>
    set((s) => {
      const prev = s.paragraphById[id];
      if (!prev) return {};

      const wasTranslated = isParagraphComplete(prev);
      const next = { ...prev, translated: text };
      const isNowTranslated = isParagraphComplete(next);

      return {
        paragraphById: {
          ...s.paragraphById,
          [id]: next,
        },
        translatedCount: wasTranslated === isNowTranslated
          ? s.translatedCount
          : s.translatedCount + (isNowTranslated ? 1 : -1),
      };
    }),

  updateAllTranslations: (translations) =>
    set((state) => {
      const ids = state.paragraphIds;
      const newById = { ...state.paragraphById };
      let count = 0;

      for (let i = 0; i < ids.length; i++) {
        const id = ids[i];
        const translated = translations[i] || newById[id]?.translated;
        if (newById[id]) {
          newById[id] = { ...newById[id], translated };
          if (isParagraphComplete(newById[id])) count++;
        }
      }

      return { paragraphById: newById, translatedCount: count };
    }),

  getChapterContent: () => {
    const state = get();
    if (!state.chapter) return null;

    const paragraphs = state.paragraphIds.map((id) => state.paragraphById[id]);

    return {
      site: state.chapter.site,
      novel_id: state.chapter.novelId,
      novel_title: state.chapter.novelTitle,
      chapter_number: state.chapter.chapterNumber,
      episode_id: state.chapter.episodeId,
      content_hash: state.chapter.contentHash,
      title: state.chapter.title,
      subtitle: state.chapter.subtitle,
      translatedTitle: state.translatedTitle,
      translatedSubtitle: state.translatedSubtitle,
      paragraphs,
      prev_url: state.chapter.prevUrl,
      next_url: state.chapter.nextUrl,
      source_url: state.chapter.sourceUrl,
    };
  },
}));
