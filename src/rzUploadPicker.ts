import { shallowRef } from 'vue'

export interface UploadRequest {
  id: number
  signal: AbortSignal
  finish: (paths: string[]) => void
}

// Each webview has one dialog. Simultaneous rz requests in separate tabs wait their turn.
export const rzUploadRequest = shallowRef<UploadRequest>()
const queue: UploadRequest[] = []
let nextId = 0

export function pickRzUploadFiles(signal: AbortSignal): Promise<string[]> {
  if (signal.aborted) return Promise.resolve([])
  return new Promise(resolve => {
    const request: UploadRequest = {
      id: ++nextId,
      signal,
      finish(paths) {
        const index = queue.indexOf(request)
        if (index < 0) return
        signal.removeEventListener('abort', abort)
        queue.splice(index, 1)
        rzUploadRequest.value = queue[0]
        resolve(paths)
      },
    }
    const abort = () => request.finish([])
    queue.push(request)
    signal.addEventListener('abort', abort, { once: true })
    rzUploadRequest.value = queue[0]
  })
}
