import type { Book } from './view.js'

export interface MobiFile {
  size: number
  slice(start?: number, end?: number): { arrayBuffer(): Promise<ArrayBuffer> }
}

export interface MobiOptions {
  unzlib: (data: Uint8Array) => Uint8Array | Promise<Uint8Array>
}

export function isMOBI(file: MobiFile): Promise<boolean>

export class MOBI {
  constructor(options: MobiOptions)
  open(file: MobiFile): Promise<Book>
}
