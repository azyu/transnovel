import { useState } from 'react';
import { ask as nativeAsk } from '@tauri-apps/plugin-dialog';
import { Modal } from '../components/common/Modal';
import { Button } from '../components/common/Button';
import { getMessages } from '../i18n';
import { isWeb } from '../platform/runtime';
import { useUIStore } from '../stores/uiStore';

type Question = { title: string; message: string; resolve: (confirmed: boolean) => void };

export function useConfirmation() {
  const [question, setQuestion] = useState<Question | null>(null);
  const language = useUIStore((state) => state.language);
  const labels = getMessages(language).common.web;
  const ask = (message: string, options: { title: string; kind: 'warning' }) => {
    if (!isWeb) return nativeAsk(message, options);
    return new Promise<boolean>(resolve => setQuestion({ title: options.title, message, resolve }));
  };
  const close = (answer: boolean) => {
    question?.resolve(answer);
    setQuestion(null);
  };
  const confirmation = question && (
    <Modal isOpen title={question.title} onClose={() => close(false)} footer={
      <>
        <Button variant="secondary" onClick={() => close(false)}>{labels.cancel}</Button>
        <Button variant="danger" onClick={() => close(true)}>{labels.confirm}</Button>
      </>
    }>
      <p className="whitespace-pre-wrap break-words">{question.message}</p>
    </Modal>
  );
  return { ask, confirmation };
}
