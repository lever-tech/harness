// Starts the client, or says why it did not start.
import start from './lh.js';

const status = document.getElementById('status');

try {
  await start();
  status.remove();
} catch (error) {
  status.textContent = `lever harness did not start: ${error}`;
  throw error;
}
