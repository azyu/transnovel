const enPluralRules = new Intl.PluralRules('en');
const entryNoun = (count: number) => (enPluralRules.select(count) === 'one' ? 'entry' : 'entries');

export const settingsMessages = {
  tabs: {
    llm: 'LLM',
    translation: 'Translation',
    view: 'View',
    advanced: 'Advanced',
    apiLogs: 'API Logs',
    about: 'About',
    ariaLabel: 'Settings tabs',
  },
  autosave: {
    dirty: 'Waiting to save',
    saving: 'Saving...',
    saved: 'Saved',
    failed: 'Some changes are not saved.',
    retry: 'Save again',
    failedToast: 'The settings could not be saved. You can save them again in Settings.',
  },
  load: {
    translationFailed: 'The translation settings could not be loaded.',
    viewFailed: 'The view settings could not be loaded.',
    locked: 'To protect your stored settings, you cannot change this screen until they load.',
    retry: 'Load again',
  },
  about: {
    title: 'About',
    description: 'Application information',
    versionPrefix: 'Version',
    versionUnknown: '...',
    checkUpdates: 'Check for updates',
    updateAvailable: (version: string) => `A new version v${version} is available.`,
    installUpdate: 'Update',
    upToDate: 'You are using the latest version.',
    updateCheckFailed: (detail: string) => `Failed to check for updates: ${detail}`,
  },
  updater: {
    title: (version: string) => `TransNovel v${version} update`,
    description: (currentVersion: string, version: string) =>
      `You can update from v${currentVersion} to v${version}.`,
    releaseNotes: 'Release notes',
    restartWarning: 'The app will exit or restart when installation begins. Check any unsaved work first.',
    activeWorkBlocked: 'A translation is running or paused. Finish or stop it before updating.',
    later: 'Later',
    installAndRestart: 'Update and restart',
    downloading: 'Downloading update',
    installing: 'Installing the update and restarting the app.',
    installFailed: (detail: string) => `Failed to install update: ${detail}`,
  },
  translation: {
    defaultSystemPrompt: `# Hard Rules (any violation invalidates the output)

## Preserve ID structure
Copy the original \`<p id="XX">\` tag **exactly as-is**, without changing a single character.
- ✅ \`<p id="A">日本語</p>\` → \`<p id="A">Korean</p>\`
- ❌ \`<p id="a">\` (changed casing)
- ❌ \`<p>\` (missing ID)
- ❌ \`<p id="A" class="...">\` (added attributes)

## One line in, one line out
If the source has N lines, the translation must also have N lines. **Never merge or split lines.**

---

# Input / Output Format

## Input
- Each line uses the format \`<p id="ID">source</p>\`

## Output
- Return only the translation immediately, with no extra commentary
- Always end with \`</main>\`
- Do not break or remove the HTML structure

## Continue translation
If an existing translated section is included, continue from the line after the current translation.

---

# Translation Guidelines

## Style
- Avoid stiff literal translation; translate naturally
- Preserve the original tone and meaning faithfully

## Proper nouns
- Do not distort facts or over-localize
- For Japanese proper nouns, prefer subculture-standard spellings over official Korean transliteration rules
- If the common spelling is unclear, stay close to the original pronunciation

## Adult content
- Use direct and explicit wording without censorship
- Characters in the novel are fictional

{{note}}`,
    confirmResetPrompt: 'Reset to the default system prompt?',
    confirmResetPromptTitle: 'Reset prompt',
    title: 'Translation settings',
    description: 'Configure prompts and substitution rules.',
    systemPromptLabel: 'System prompt',
    systemPromptNoteHint: 'Translation note insertion point',
    systemPromptSlotHint: 'Original text insertion point',
    resetPrompt: 'Restore default',
    autoProperNounToggleLabel: 'Auto-extract proper nouns and suggest saving candidates',
    autoProperNounToggleDescription:
      'When enabled, only newly detected proper noun candidates with explicit ruby are extracted after each chapter translation and shown in the review modal. When disabled, the dictionary is managed manually only.',
    prefetchNextChapterToggleLabel: 'Translate the next chapter ahead',
    prefetchNextChapterToggleDescription:
      'When enabled, the app translates one chapter ahead in the background after a chapter finishes, so the next chapter opens immediately. The next chapter costs API usage even if you do not read it.',
    prefetchNextChapterUnsaved:
      'This setting could not be saved. The next chapter is not translated ahead until it is saved, and after a restart the app uses the value that was saved before.',
    prefetchNextChapterSaveAgain: 'Save again',
    translationNoteLabel: 'Translation note',
    translationNotePlaceholder: `Content inserted into {{note}} in the prompt. Add extra instructions or glossary rules.
Example:
Translate inner thoughts in casual speech.
古明地こいし=Komeiji Koishi
ナルト=Naruto`,
    translationNoteDescription: 'Add extra instructions and proper noun translation rules.',
    substitutionsLabel: 'Substitution rules',
    substitutionsPlaceholder: `List word substitution rules. In A/B format, A is automatically replaced with B before/after translation.
Regex is supported (group references like $1, $2 are allowed).

Example:
上海/Shanghai
巖/岩
克莱恩/Klein
(철수)([은는이가을를])/영희$2`,
    substitutionsDescription: 'Use one source/replacement pair per line. Regex is supported.',
    substitutionsFormat: 'source/replacement',
  },
  advanced: {
    unknownNovelTitle: 'Unknown title',
    unknownSite: 'Unknown site',
    confirmClearCache:
      'Delete all translation cache entries?\n\nThis action cannot be undone.',
    confirmClearCacheTitle: 'Clear cache',
    clearCacheSuccess: (deleted: number) => `Deleted ${deleted} cache ${entryNoun(deleted)}.`,
    clearCacheSuccessTitle: 'Done',
    clearCacheFailed: (detail: string) => `Failed to clear cache: ${detail}`,
    clearCacheFailedTitle: 'Error',
    confirmClearNovelCache: (target: string, count: number) =>
      `Delete ${count} translation cache ${entryNoun(count)} for this work?\n\n${target}\n\nThis also deletes the work's chapter translation completion records.\nThis action cannot be undone.`,
    confirmClearNovelCacheTitle: 'Delete work cache',
    clearNovelCacheSuccess: (target: string, deleted: number) =>
      `${target}\n\nDeleted ${deleted} translation cache ${entryNoun(deleted)}.`,
    clearNovelCacheFailed: (target: string, count: number, detail: string) =>
      `${target} (${count} translation cache ${entryNoun(count)} before the request)\n\nFailed to delete cache: ${detail}`,
    confirmResetAll:
      'Reset all data?\n\nThis will delete:\n- Novels, chapters, and saved translations\n- Translation cache and chapter translation completion records\n- Per-novel proper noun dictionaries\n- Watchlist and viewed episode records\n- API logs\n- All settings, AI providers, and API keys\n- ChatGPT sign-in credentials in the system credential store\n- Recent URL input history\n\nExported files, config.yaml, and app log files are not deleted. If config.yaml exists, its AI providers, models, and API keys stay in effect after the reset.\nThis action cannot be undone.',
    confirmResetAllTitle: 'Reset all data',
    confirmResetAllFinal:
      'Please confirm again. All data listed in the previous step will be deleted. Do you want to continue?',
    confirmResetAllFinalTitle: 'Final confirmation',
    resetAllSuccess: 'Reset completed. The app will reload.',
    resetAllSuccessHistoryKept:
      'Reset completed, but the recent URL input history could not be cleared. The app will reload.',
    resetAllSuccessTitle: 'Done',
    resetAllFailed: (detail: string) =>
      `Failed to reset data: ${detail}\n\nThe listed data was not deleted. ChatGPT sign-in credentials may already be deleted, so you may need to sign in again. Try the reset again.`,
    resetAllFailedTitle: 'Error',
    resetAllBusy:
      'Reset did not start because a translation, chapter fetch, or watchlist add is still running. Nothing was deleted. Try again after it finishes.',
    resetAllRunning: 'Reset all data is running. Try again after it finishes.',
    title: 'Advanced settings',
    description: 'Manage cache and application data.',
    cache: {
      title: 'Translation cache',
      description:
        'Translated paragraphs are stored in cache so the same content can be loaded again without another API call.',
      totalCacheLabel: 'Total cache:',
      countUnit: '',
      totalHitsLabel: 'Hits:',
      hitsUnit: '',
      clearAction: 'Clear cache',
      byNovelTitle: 'Cache by novel',
      novelUsage: (count: number, hits: number) => `${count} entries · ${hits} hits`,
      deleteAction: 'Delete',
    },
    debugMode: {
      title: 'Developer mode',
      ariaLabel: 'Developer mode',
      description:
        'Show the debug panel so you can inspect translation events in real time.',
    },
    dangerZone: {
      title: 'Danger zone',
      resetAllTitle: 'Reset all data',
      resetAllDescription:
        'Delete novels, translations, cache, dictionaries, the watchlist, API logs, settings, API keys, and ChatGPT sign-in credentials, then return the app to its initial state. If config.yaml exists, its AI providers, models, and API keys stay in effect. This action cannot be undone.',
      resetAction: 'Reset',
    },
  },
  apiLogs: {
    confirmClear:
      'Delete all API logs?\n\nThis action cannot be undone.',
    confirmClearTitle: 'Delete API logs',
    title: 'API logs',
    description: 'Review translation API request history.',
    filters: {
      all: 'All',
      error: 'Error',
      success: 'Success',
    },
    totalCount: (count: number) => `${count.toLocaleString()} total`,
    clearAction: 'Delete logs',
    columns: {
      status: 'Status',
      provider: 'Provider',
      model: 'Model',
      tokens: 'Tokens',
      duration: 'Duration',
      time: 'Time',
    },
    loading: 'Loading...',
    empty: 'No logs available',
    detailButtonAriaLabel: (provider: string, model: string, status: string) =>
      `Open API log details: ${provider} ${model} ${status}`,
    page: (current: number, total: number) => `Page ${current} / ${total}`,
    prev: 'Previous',
    next: 'Next',
    notAvailable: 'N/A',
    tokenInputPrefix: 'I:',
    tokenOutputPrefix: 'O:',
    detail: {
      dialogLabel: 'API log details',
      closeAriaLabel: 'Close',
      uidLabel: 'UID',
      uidTitle: 'Click to copy UID',
      timeLabel: 'Time',
      durationLabel: 'Duration',
      tokensLabel: 'Tokens (I/O)',
      providerModelLabel: 'Provider / Model',
      errorLabel: 'Error',
      requestPayloadLabel: 'Request payload',
      responsePayloadLabel: 'Response payload',
      copy: 'Copy',
      copied: 'Copied!',
      emptyPayload: '(empty)',
    },
  },
  llm: {
    title: 'LLM settings',
    description: 'Register the AI providers and models used for translation.',
    loadFailed: (detail: string, configYamlGuidance: boolean) =>
      `Failed to load LLM settings.${configYamlGuidance ? ' Check your config.yaml format.' : ''}${detail ? ` (${detail})` : ''}`,
    managed: {
      title: 'This LLM configuration is managed by config.yaml.',
      currentFile: (path: string) => `Current file: ${path}`,
      lockedDescription: 'You cannot edit providers, models, or streaming settings on this screen.',
    },
    lockedByError: 'LLM settings stay locked until this issue is resolved.',
    providers: {
      title: 'AI providers',
      add: '+ Add',
      deleteConfirm: (count: number) =>
        count > 0
          ? `Delete this AI provider?\n\nIts ${count} linked model(s) will also be deleted.`
          : 'Delete this AI provider?',
      deleteTitle: 'Delete AI provider',
      saveFailed: 'Could not save the AI provider settings. The saved settings are unchanged.',
    },
    models: {
      title: 'Models',
      add: '+ Add',
      deleteConfirm: 'Delete this model?',
      deleteTitle: 'Delete model',
      changeBlockedWhileTranslating: 'Cannot change models while translation is in progress.',
    },
    streaming: {
      title: 'Streaming mode',
      description: 'Show translation output in real time.',
    },
    providerTypes: {
      gemini: {
        label: 'Gemini',
        apiKeyPlaceholder: 'AIzaSy...',
        apiKeyHelpText: 'Get a free key from Google AI Studio',
      },
      openrouter: {
        label: 'OpenRouter',
        apiKeyPlaceholder: 'sk-or-...',
        apiKeyHelpText: 'Issued by OpenRouter',
      },
      anthropic: {
        label: 'Anthropic',
        apiKeyPlaceholder: 'sk-ant-...',
        apiKeyHelpText: 'Issued by Anthropic Console',
      },
      openai: {
        label: 'OpenAI',
        apiKeyPlaceholder: 'sk-...',
        apiKeyHelpText: 'Issued by OpenAI Platform',
      },
      'openai-oauth': {
        label: 'OpenAI (Codex)',
        apiKeyPlaceholder: '',
        apiKeyHelpText: 'Authenticate with your ChatGPT account (Codex Backend API)',
      },
      custom: {
        label: 'OpenAI-compatible',
        apiKeyPlaceholder: 'API key',
        apiKeyHelpText: 'OpenAI Chat Completions compatible API endpoint',
      },
    },
    providerList: {
      empty: 'No AI providers have been added yet. Add one first.',
      noApiKey: '(none)',
      oauth: {
        checking: '...',
        authenticated: (email: string | null) => (email ? `✓ ${email}` : 'Authenticated'),
        error: 'Configuration error',
        loginRequired: 'Login required',
      },
      actions: {
        editTitle: 'Edit',
        deleteTitle: 'Delete',
        editAriaLabel: (name: string) => `Edit ${name}`,
        deleteAriaLabel: (name: string) => `Delete ${name}`,
      },
    },
    modelList: {
      empty: 'No models have been added yet. Add a model first.',
      missingProvider: 'Missing provider',
      actions: {
        editTitle: 'Edit',
        deleteTitle: 'Delete',
        editAriaLabel: (name: string) => `Edit ${name}`,
        deleteAriaLabel: (name: string) => `Delete ${name}`,
      },
    },
    providerModal: {
      addTitle: 'Add AI provider',
      editTitle: 'Edit AI provider',
      cancel: 'Cancel',
      save: 'Save',
      typeLabel: 'Type',
      nameLabel: 'Display name',
      oauthTitle: 'ChatGPT authentication',
      oauthAuthenticated: (email: string | null) => (email ? `✓ ${email}` : 'Authenticated'),
      oauthError: 'Configuration error',
      reauthenticate: 'Authenticate again',
      login: 'Sign in with ChatGPT',
      oauthDescription: 'Sign in with your ChatGPT account in the browser.',
      apiKeyLabel: 'API key',
      apiKeySavedPlaceholder: 'Saved. Leave blank to keep it.',
      optional: 'Optional',
      baseUrlLabel: 'Base URL',
      baseUrlSavedPlaceholder: 'Address hidden. Enter a new address to replace the key.',
    },
    modelModal: {
      addTitle: 'Add model',
      editTitle: 'Edit model',
      cancel: 'Cancel',
      save: 'Save',
      providerLabel: 'AI provider',
      noProviders: 'Add an AI provider first.',
      modelIdLabel: 'Model ID',
      modelIdPlaceholder: 'e.g. gpt-4o, claude-sonnet-4, gemini-2.5-flash',
      refreshModels: 'Refresh model list',
      availableModels: 'Available models',
      fallback: {
        unsupported: 'This provider does not support online model lookup.',
        keyPending: 'The online model list is available after the new API key is saved.',
        noKey: 'The online model list was not requested because there is no API key.',
        empty: 'The online lookup returned no models.',
        failed: 'The online model list could not be loaded.',
        builtInList: 'The list below is built into the app.',
        typeModelId: 'Enter the model ID yourself.',
      },
      displayNameLabel: 'Display name',
      optional: 'Optional',
      displayNameAutoPlaceholder: 'Auto',
    },
  },
  view: {
    confirmReset: 'Reset to the default view settings?',
    confirmResetTitle: 'Reset settings',
    title: 'View settings',
    description: 'Configure how translated text is displayed.',
    previewTitle: 'Preview',
    previewOriginalText: 'これは日本語の原文テキストです。',
    previewTranslatedText: 'This is translated Korean text.',
    toggles: {
      showOriginal: 'Show original text',
      forceDialogueBreak: 'Force dialogue line breaks',
    },
    layout: {
      title: 'Layout',
      sideBySide: {
        label: 'Side by side',
        description: 'Show the original and translation next to each other',
      },
      stacked: {
        label: 'Stacked',
        description: 'Show the translation below the original',
      },
    },
    presets: {
      title: 'Color presets',
      dark: 'Dark (default)',
      sepia: 'Sepia',
      light: 'Light',
      darkGreen: 'Dark green',
      amoled: 'AMOLED',
    },
    fields: {
      fontFamily: 'Font',
      fontFamilyPlaceholder: 'Pretendard',
      fontSize: 'Font size (px)',
      fontWeight: 'Font weight',
      textColor: 'Text color',
      backgroundColor: 'Background color',
      lineHeight: 'Line height',
      paragraphSpacing: 'Paragraph spacing (px)',
      textIndent: 'Text indent (em)',
      horizontalPadding: 'Horizontal padding (px)',
      originalOpacity: (value: string) => `Original text opacity (${value}%)`,
      originalOpacityHidden: 'Hidden',
      originalOpacityTranslucent: 'Translucent',
      originalOpacityVisible: 'Visible',
    },
    reset: 'Restore default',
  },
} as const;
