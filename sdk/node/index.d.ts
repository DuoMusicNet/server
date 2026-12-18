import type { Server } from 'node:http'
import type { Readable } from 'node:stream'

export type MusicalReference = {
  title: string
  artist: string
  album?: string
  duration?: number
  isrc?: string
  recordingId?: string
  releaseId?: string
  artistMbid?: string
  externalIds?: Partial<Record<'spotify'|'deezer'|'appleMusic',string>>
  genre?: string
  year?: number
  explicit?: boolean
}
export interface Track extends MusicalReference {
  id: string
  duration: number
  albumId?: string
  artistId?: string
  artists?: Artist[]
  coverId?: string
  codec?: string
  sampleRate?: number
  bitrate?: number
  producer?: string
  lyricist?: string
  composer?: string
  mood?: string
  bpm?: number
  /** Static artwork above the base cover: absolute HTTPS or the core's artwork path. */
  coverUrlHi?: string
  /** Animated cover (Apple Music loop, HLS) and its static poster frame. */
  coverMotionUrl?: string
  coverMotionTallUrl?: string
  coverMotionPoster?: string
  coverMotionTallPoster?: string
}
export interface Artist { id:string, name:string, imageId?:string, bio?:string }
export interface Collection { id:string, title:string, trackCount:number, coverId?:string, artist?:string, year?:number,
  coverUrlHi?:string, coverMotionUrl?:string, coverMotionTallUrl?:string, coverMotionPoster?:string, coverMotionTallPoster?:string }
export interface Catalog { tracks?:Track[], artists?:Artist[], albums?:Collection[], playlists?:Collection[] }
export type Media = { type:string, etag?:string } & ({data:Buffer} | {size:number, open:(start:number,endInclusive:number)=>Readable|Promise<Readable>})
export type RequestState = { id:string } & ({ status:'processing'|'rejected' }|{status:'ready',trackId:string}|{status:'ready',albumId:string})
type Kind = 'tracks'|'artists'|'albums'|'playlists'
type Handler<P,R> = (input:P&{signal:AbortSignal}) => R|null|undefined|Promise<R|null|undefined>
type Page = {offset:number,limit:number}
export interface Handlers {
  search?: Handler<{q:string},Catalog>
  featured?: Handler<{},Catalog>
  list?: Handler<Page&{kind:Kind,artist?:string},Page&{total:number,items:(Track|Artist|Collection)[]}>
  detail?: Handler<{kind:Kind,id:string},Track|(Collection&{tracks:Track[]})|({artist:Artist}&Catalog)>
  lyrics?: Handler<{id:string,query:URLSearchParams},string>
  audio?: Handler<{id:string,query:URLSearchParams},Media>
  artwork?: Handler<{id:string,query:URLSearchParams},Media>
  /** Optional protected rendition: ClearKey keys plus a DASH MPD whose segment references are relative to the core audio route. */
  playback?: Handler<{id:string,query:URLSearchParams},{drm:'clearkey',keys:Record<string,string>,manifest:string,info?:{codec?:string,bitrate?:number,sampleRate?:number}}>
  metadata?: Handler<{id:string},MusicalReference&{producer?:string,lyricist?:string,composer?:string,label?:string,mood?:string,bio?:string}>
  translation?: Handler<{id:string,language:string},{lyrics:string}>
  recommendations?: Handler<{seed:string,limit:number},{tracks:Track[]}>
  imports?: Handler<{provider:'deezer'|'spotify'|'appleMusic'|'tidal'|'musicbrainz',id:string},{name:string,tracks:MusicalReference[]}>
  submitRequest?: Handler<{id:string,kind:'track'|'album',song:MusicalReference},RequestState>
  requestStatus?: Handler<{id:string},RequestState>
}
export function createModule(options:{name:string,token:string,handlers:Handlers,download?:boolean}): Server
