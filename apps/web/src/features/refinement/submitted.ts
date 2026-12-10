import { createContext } from 'react';

export const EditSubmitted = createContext<(jobId: string) => void>(() => {});
