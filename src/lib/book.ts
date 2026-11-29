import { EPUB } from 'foliate-js/epub.js'
import { MOBI, type MobiFile } from 'foliate-js/mobi.js'
import type { Book } from 'foliate-js/view.js'
import { relativizeCSS, relativizeHTML } from './css-scale'
import { ipc, type ZipEntry } from './ipc'

// WebView2 and Android's WebView both serve custom schemes at http://<scheme>.localhost
const ORIGIN = 'http://turn.localhost'
const HTML_TYPES = new Set(['application/xhtml+xml', 'text/html'])

export const BOOK_EXTENSIONS = ['epub', 'mobi', 'azw3', 'azw'] as const
export const isBookFile = (p: string) => /\.(epub|mobi|azw3|azw)$/i.test(p)

export type BookFormat = 'epub' | 'mobi'

export interface LoadedBook {
  book: Book
  format: BookFormat
  close(): void
}

const decode = (buf: ArrayBuffer) => {
  const b = new Uint8Array(buf, 0, Math.min(2, buf.byteLength))
  if (b[0] === 0xff && b[1] === 0xfe) return new TextDecoder('utf-16le').decode(buf)
  if (b[0] === 0xfe && b[1] === 0xff) return new TextDecoder('utf-16be').decode(buf)
  return new TextDecoder().decode(buf)
}

async function unzlib(data: Uint8Array): Promise<Uint8Array> {
  const stream = new Blob([new Uint8Array(data)]).stream().pipeThrough(new DecompressionStream('deflate'))
  return new Uint8Array(await new Response(stream).arrayBuffer())
}

async function loadEpubBook(id: number, entries: ZipEntry[]): Promise<Book> {
  const sizes = new Map<string, number>()
  const lower = new Map<string, string>()
  for (const e of entries) {
    sizes.set(e.name, e.size)
    lower.set(e.name.toLowerCase(), e.name)
  }
  // Some EPUBs reference files with the wrong letter case.
  const resolve = (name: string) => (sizes.has(name) ? name : lower.get(name.toLowerCase()))

  const fetchEntry = async (name: string) => {
    const real = resolve(name)
    if (!real) return null
    const url = `${ORIGIN}/${id}/${real.split('/').map(encodeURIComponent).join('/')}`
    const res = await fetch(url)
    return res.ok ? res : null
  }

  return new EPUB({
    loadText: async (name: string) => {
      const res = await fetchEntry(name)
      return res ? decode(await res.arrayBuffer()) : null
    },
    loadBlob: async (name: string) => {
      const res = await fetchEntry(name)
      return res ? res.blob() : null
    },
    getSize: (name: string) => sizes.get(resolve(name) ?? '') ?? 0,
  }).init()
}

function makeMobiFile(id: number, size: number): { file: MobiFile; clear(): void } {
  const CHUNK = 256 * 1024
  let cacheBuf: Uint8Array<ArrayBuffer> | null = null
  let cacheStart = 0
  let cacheEnd = 0
  let lastStart = 0
  let lastEnd = 0

  const fetchRange = async (s: number, e: number): Promise<Uint8Array<ArrayBuffer>> => {
    const res = await fetch(`${ORIGIN}/${id}/${s}-${e}`)
    if (!res.ok) throw new Error(`读取书籍数据失败 (${res.status})`)
    return new Uint8Array(await res.arrayBuffer())
  }

  const slice = (start = 0, end = size) => ({
    async arrayBuffer(): Promise<ArrayBuffer> {
      const s = start < 0 ? Math.max(0, size + start) : Math.min(start, size)
      const e = end < 0 ? Math.max(0, size + end) : Math.min(end, size)
      if (s >= e) return new ArrayBuffer(0)

      if (cacheBuf && s >= cacheStart && e <= cacheEnd) {
        lastStart = s
        lastEnd = e
        return cacheBuf.slice(s - cacheStart, e - cacheStart).buffer
      }

      const len = e - s
      const forward = s === 0 || s === lastEnd || (cacheBuf != null && s >= cacheStart && s <= cacheEnd)
      const backward = e === lastStart

      if (len < CHUNK && (forward || backward)) {
        const fetchStart = backward ? Math.max(0, e - CHUNK) : s
        const fetchEnd = backward ? e : Math.min(size, s + CHUNK)
        const buf = await fetchRange(fetchStart, fetchEnd)
        cacheBuf = buf
        cacheStart = fetchStart
        cacheEnd = fetchStart + buf.byteLength
        lastStart = s
        lastEnd = e
        const from = Math.min(s - cacheStart, buf.byteLength)
        const to = Math.min(e - cacheStart, buf.byteLength)
        return buf.slice(from, to).buffer
      }

      const buf = await fetchRange(s, e)
      lastStart = s
      lastEnd = e
      return buf.buffer
    },
  })

  return {
    file: { size, slice },
    clear: () => {
      cacheBuf = null
      cacheStart = 0
      cacheEnd = 0
    },
  }
}

function attachTransforms(book: Book) {
  // Never run scripts from books. The CSP blocks them too; this keeps them
  // from even being loaded.
  book.transformTarget?.addEventListener('load', e => {
    const detail = (e as CustomEvent<{ isScript: boolean; allow: boolean }>).detail
    if (detail.isScript) detail.allow = false
  })
  // Make absolute font sizes follow Turn's font size (not for fixed layout,
  // where px positioning is the design).
  if (book.rendition?.layout !== 'pre-paginated')
    book.transformTarget?.addEventListener('data', e => {
      const detail = (e as CustomEvent<{ type: string; data: unknown }>).detail
      const f = detail.type === 'text/css' ? relativizeCSS : HTML_TYPES.has(detail.type) ? relativizeHTML : null
      if (f) detail.data = Promise.resolve(detail.data).then(d => (typeof d === 'string' ? f(d) : d))
    })
}

/**
 * Open a book (EPUB or MOBI/AZW3) through the Rust side. Only metadata/directory
 * is read up front; entries or byte ranges are fetched lazily via `turn://`.
 */
export async function loadBook(path: string): Promise<LoadedBook> {
  const opened = await ipc.openBook(path)
  let clearCache: (() => void) | undefined
  try {
    let book: Book
    let format: BookFormat
    if (opened.format === 'epub') {
      format = 'epub'
      book = await loadEpubBook(opened.id, opened.entries)
    } else {
      format = 'mobi'
      const mobi = makeMobiFile(opened.id, opened.size)
      clearCache = mobi.clear
      book = await new MOBI({ unzlib }).open(mobi.file)
    }
    attachTransforms(book)
    return {
      book,
      format,
      close: () => {
        clearCache?.()
        book.destroy?.()
        ipc.closeBook(opened.id).catch(() => {})
      },
    }
  } catch (e) {
    clearCache?.()
    ipc.closeBook(opened.id).catch(() => {})
    throw e
  }
}

const PLACEHOLDER_TITLES = new Set(['unknown', 'untitled', 'untitled book', 'no title'])

export const isPlaceholderTitle = (title: string) => {
  const t = title.trim().toLowerCase()
  return !t || PLACEHOLDER_TITLES.has(t)
}

export function fallbackTitle(path: string) {
  const name = path.split(/[\\/]/).pop()?.replace(/\.(epub|mobi|azw3|azw)$/i, '').trim()
  // Imported copies (Android) are named by content hash, which is no title.
  return name && !/^[0-9a-f]{16}$/.test(name) ? name : '未命名'
}

const langString = (x: unknown): string => {
  if (!x) return ''
  if (typeof x === 'string') return x
  if (typeof x === 'object') {
    const values = Object.values(x as Record<string, unknown>).filter((v): v is string => typeof v === 'string')
    return values.find(v => !isPlaceholderTitle(v)) ?? values.find(v => v.trim()) ?? ''
  }
  return ''
}

const contributor = (x: unknown): string => {
  if (!x) return ''
  if (Array.isArray(x)) return x.map(contributor).filter(Boolean).join('、')
  if (typeof x === 'string') return x
  if (typeof x === 'object' && 'name' in (x as object)) return langString((x as { name: unknown }).name)
  return ''
}

export function bookInfo(book: Book, path: string) {
  const meta = book.metadata ?? {}
  const raw = langString(meta.title).trim()
  return {
    title: isPlaceholderTitle(raw) ? fallbackTitle(path) : raw,
    author: contributor(meta.author).trim(),
  }
}

/** A small WebP data URL of the cover for the bookshelf. */
export async function coverThumb(book: Book, width = 240): Promise<string | undefined> {
  const blob = await book.getCover().catch(() => null)
  if (!blob) return
  const url = URL.createObjectURL(blob)
  try {
    const img = new Image()
    img.src = url
    await img.decode()
    if (!img.naturalWidth) return
    const w = Math.min(width, img.naturalWidth)
    const h = Math.round((img.naturalHeight / img.naturalWidth) * w)
    const canvas = document.createElement('canvas')
    canvas.width = w
    canvas.height = h
    const ctx = canvas.getContext('2d')
    if (!ctx) return
    ctx.imageSmoothingQuality = 'high'
    ctx.drawImage(img, 0, 0, w, h)
    return canvas.toDataURL('image/webp', 0.82)
  } catch {
    return
  } finally {
    URL.revokeObjectURL(url)
  }
}
