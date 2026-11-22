import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';

const root = document.getElementById('root');

if (!root) {
  throw new Error('The DevOS root element is missing.');
}

createRoot(root).render(
  <StrictMode>
    <main>
      <h1>DevOS</h1>
    </main>
  </StrictMode>,
);
