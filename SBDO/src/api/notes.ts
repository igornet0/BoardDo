import { request } from './client'

export type NoteAuthor = 'user' | 'agent'
export type NoteKind = 'text' | 'table' | 'task'
export type TaskStatus = 'todo' | 'in_progress' | 'done' | 'blocked'

export interface TextContent {
  text: string
}
export interface TaskContent {
  title: string
}
export interface TableContent {
  columns: string[]
  rows: string[][]
}

export interface NoteTopic {
  id: string
  title: string
  author: NoteAuthor
  created_at: string
  updated_at: string
  block_count: number
}

export interface NoteBlock {
  id: string
  topic_id: string
  kind: NoteKind
  content: Record<string, unknown>
  status: TaskStatus | null
  author: NoteAuthor
  position: number
  created_at: string
  updated_at: string
}

export interface TopicDetail {
  topic: NoteTopic
  blocks: NoteBlock[]
}

export interface NewBlock {
  kind: NoteKind
  content: TextContent | TaskContent | TableContent
  status?: TaskStatus
  author?: NoteAuthor
}

export function listTopics(author?: NoteAuthor) {
  return request<NoteTopic[]>(`/api/notes/topics${author ? `?author=${author}` : ''}`)
}

export function createTopic(title: string, author: NoteAuthor = 'user') {
  return request<TopicDetail>('/api/notes/topics', {
    method: 'POST',
    body: JSON.stringify({ title, author }),
  })
}

export function getTopic(id: string) {
  return request<TopicDetail>(`/api/notes/topics/${id}`)
}

export function renameTopic(id: string, title: string) {
  return request<TopicDetail>(`/api/notes/topics/${id}`, {
    method: 'PUT',
    body: JSON.stringify({ title }),
  })
}

export function deleteTopic(id: string) {
  return request<void>(`/api/notes/topics/${id}`, { method: 'DELETE' })
}

export function createBlock(topicId: string, body: NewBlock) {
  return request<NoteBlock>(`/api/notes/topics/${topicId}/blocks`, {
    method: 'POST',
    body: JSON.stringify(body),
  })
}

export function updateBlock(
  id: string,
  body: { content?: NewBlock['content']; status?: TaskStatus; position?: number },
) {
  return request<NoteBlock>(`/api/notes/blocks/${id}`, {
    method: 'PUT',
    body: JSON.stringify(body),
  })
}

export function deleteBlock(id: string) {
  return request<void>(`/api/notes/blocks/${id}`, { method: 'DELETE' })
}
