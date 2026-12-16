import { useEffect, useMemo, useState } from 'react'
import {
  createBlock,
  createTopic,
  deleteBlock,
  deleteTopic,
  getTopic,
  listTopics,
  renameTopic,
  updateBlock,
  type NoteAuthor,
  type NoteBlock,
  type NoteKind,
  type NoteTopic,
  type TableContent,
  type TaskStatus,
} from '../api/notes'
import { usePreferences } from '../settings/PreferencesContext'
import type { MessageKey } from '../i18n/messages'
import { Modal, useConfirm } from '../ui/Modal'
import { Badge, EmptyState, Notice, SearchInput, Segmented, type Tone } from '../ui/primitives'
import { MiniMarkdown } from '../ui/MiniMarkdown'
import { formatDateTime, formatRelative } from '../ui/format'
import { IconBot, IconCheck, IconEdit, IconLog, IconPlus, IconRefresh, IconTrash, IconUser } from '../ui/icons'

interface Props {
  open: boolean
  onClose: () => void
}

type Filter = 'all' | NoteAuthor

const STATUSES: TaskStatus[] = ['todo', 'in_progress', 'done', 'blocked']

const STATUS_TONE: Record<TaskStatus, Tone> = {
  todo: 'neutral',
  in_progress: 'info',
  done: 'success',
  blocked: 'error',
}

function AuthorBadge({ author }: { author: NoteAuthor }) {
  const { t } = usePreferences()
  return (
    <Badge tone={author === 'agent' ? 'ai' : 'neutral'}>
      {author === 'agent' ? <IconBot size={12} /> : <IconUser size={12} />}
      {t(`notes.author.${author}` as MessageKey)}
    </Badge>
  )
}

/** Normalises whatever is stored into a rectangular string table. */
function toTable(content: Record<string, unknown>): TableContent {
  const columns = Array.isArray(content.columns) ? content.columns.map((c) => String(c ?? '')) : []
  const rawRows = Array.isArray(content.rows) ? content.rows : []
  const width = Math.max(columns.length, ...rawRows.map((r) => (Array.isArray(r) ? r.length : 0)), 1)
  while (columns.length < width) columns.push('')
  const rows = rawRows.map((r) => {
    const row = Array.isArray(r) ? r.map((c) => String(c ?? '')) : []
    while (row.length < width) row.push('')
    return row
  })
  return { columns, rows }
}

export function NotesPanel({ open, onClose }: Props) {
  const { t, locale } = usePreferences()
  const confirm = useConfirm()
  const [topics, setTopics] = useState<NoteTopic[]>([])
  const [loading, setLoading] = useState(false)
  const [message, setMessage] = useState<string | null>(null)
  const [query, setQuery] = useState('')
  const [filter, setFilter] = useState<Filter>('all')
  const [newTitle, setNewTitle] = useState('')
  const [selectedId, setSelectedId] = useState<string | null>(null)
  const [topic, setTopic] = useState<NoteTopic | null>(null)
  const [blocks, setBlocks] = useState<NoteBlock[]>([])
  const [renaming, setRenaming] = useState<string | null>(null)

  async function refresh() {
    setLoading(true)
    try {
      setTopics(await listTopics())
    } catch (err) {
      setMessage(String(err))
    } finally {
      setLoading(false)
    }
  }

  async function load(id: string) {
    try {
      const detail = await getTopic(id)
      setTopic(detail.topic)
      setBlocks(detail.blocks)
    } catch (err) {
      setMessage(String(err))
    }
  }

  useEffect(() => {
    if (open) {
      setMessage(null)
      void refresh()
      if (selectedId) void load(selectedId)
    }
  }, [open])

  useEffect(() => {
    setRenaming(null)
    if (selectedId) void load(selectedId)
    else {
      setTopic(null)
      setBlocks([])
    }
  }, [selectedId])

  const visible = useMemo(() => {
    const q = query.trim().toLowerCase()
    return topics.filter(
      (i) => (filter === 'all' || i.author === filter) && (!q || i.title.toLowerCase().includes(q)),
    )
  }, [topics, query, filter])

  const counts = {
    all: topics.length,
    user: topics.filter((i) => i.author === 'user').length,
    agent: topics.filter((i) => i.author === 'agent').length,
  }

  async function addTopic() {
    const title = newTitle.trim()
    if (!title) return
    try {
      const created = await createTopic(title)
      setNewTitle('')
      await refresh()
      setSelectedId(created.topic.id)
    } catch (err) {
      setMessage(String(err))
    }
  }

  async function saveTitle() {
    if (!topic || renaming === null) return
    const title = renaming.trim()
    setRenaming(null)
    if (!title || title === topic.title) return
    try {
      const updated = await renameTopic(topic.id, title)
      setTopic(updated.topic)
      await refresh()
    } catch (err) {
      setMessage(String(err))
    }
  }

  async function removeTopic() {
    if (!topic) return
    const ok = await confirm({
      title: t('notes.deleteTopic'),
      message: t('notes.confirmDeleteTopic', { name: topic.title }),
      confirmLabel: t('notes.deleteTopic'),
      danger: true,
    })
    if (!ok) return
    try {
      await deleteTopic(topic.id)
      setSelectedId(null)
      await refresh()
    } catch (err) {
      setMessage(String(err))
    }
  }

  async function addBlock(kind: NoteKind) {
    if (!topic) return
    const content =
      kind === 'text'
        ? { text: '' }
        : kind === 'task'
          ? { title: t('notes.newTask') }
          : { columns: [t('notes.column', { n: 1 }), t('notes.column', { n: 2 })], rows: [['', '']] }
    try {
      const block = await createBlock(topic.id, { kind, content })
      setBlocks((prev) => [...prev, block])
      void refresh()
    } catch (err) {
      setMessage(String(err))
    }
  }

  async function patchBlock(id: string, body: Parameters<typeof updateBlock>[1]) {
    try {
      const updated = await updateBlock(id, body)
      setBlocks((prev) => prev.map((b) => (b.id === id ? updated : b)))
    } catch (err) {
      setMessage(String(err))
    }
  }

  async function removeBlock(id: string) {
    const ok = await confirm({
      title: t('notes.deleteBlock'),
      message: t('notes.confirmDeleteBlock'),
      confirmLabel: t('notes.deleteBlock'),
      danger: true,
    })
    if (!ok) return
    try {
      await deleteBlock(id)
      setBlocks((prev) => prev.filter((b) => b.id !== id))
      void refresh()
    } catch (err) {
      setMessage(String(err))
    }
  }

  const taskStats = useMemo(() => {
    const tasks = blocks.filter((b) => b.kind === 'task')
    return { total: tasks.length, done: tasks.filter((b) => b.status === 'done').length }
  }, [blocks])

  return (
    <Modal
      open={open}
      onClose={onClose}
      size="xl"
      icon={<IconLog size={18} />}
      title={t('notes.title')}
      subtitle={t('notes.hint')}
      actions={
        <button
          type="button"
          className="icon-btn"
          disabled={loading}
          onClick={() => {
            void refresh()
            if (selectedId) void load(selectedId)
          }}
          data-tip={t('common.refresh')}
          aria-label={t('common.refresh')}
        >
          <IconRefresh size={15} className={loading ? 'spin' : undefined} />
        </button>
      }
    >
      <Notice text={message} onDismiss={() => setMessage(null)} />

      <div className="notes">
        <aside className="notes__side">
          <SearchInput value={query} onChange={setQuery} placeholder={t('notes.search')} />
          <Segmented<Filter>
            value={filter}
            onChange={setFilter}
            options={[
              { value: 'all', label: `${t('notes.filter.all')} · ${counts.all}` },
              { value: 'user', label: `${t('notes.filter.user')} · ${counts.user}` },
              { value: 'agent', label: `${t('notes.filter.agent')} · ${counts.agent}` },
            ]}
          />
          <form
            className="notes__new"
            onSubmit={(e) => {
              e.preventDefault()
              void addTopic()
            }}
          >
            <input value={newTitle} onChange={(e) => setNewTitle(e.target.value)} placeholder={t('notes.newTopic')} />
            <button type="submit" className="btn btn--primary btn--sm" disabled={!newTitle.trim()}>
              <IconPlus size={14} />
            </button>
          </form>

          {topics.length === 0 && !loading ? (
            <EmptyState compact icon={<IconLog size={20} />} title={t('notes.empty')} hint={t('notes.emptyHint')} />
          ) : visible.length === 0 ? (
            <EmptyState compact title={t('notes.noMatch')} />
          ) : (
            <ul className="notes__list">
              {visible.map((item) => (
                <li key={item.id}>
                  <button
                    type="button"
                    className={`notes__topic${item.id === selectedId ? ' is-active' : ''}`}
                    onClick={() => setSelectedId(item.id)}
                  >
                    <span className="notes__topic-title">
                      {item.author === 'agent' ? <IconBot size={13} /> : <IconUser size={13} />}
                      {item.title}
                    </span>
                    <span className="notes__topic-meta" title={formatDateTime(item.updated_at, locale)}>
                      {t('notes.blocks', { n: item.block_count })} · {formatRelative(item.updated_at, locale)}
                    </span>
                  </button>
                </li>
              ))}
            </ul>
          )}
        </aside>

        <section className="notes__main">
          {!topic ? (
            <EmptyState icon={<IconLog size={22} />} title={t('notes.selectTopic')} />
          ) : (
            <>
              <header className="notes__head">
                {renaming !== null ? (
                  <input
                    autoFocus
                    value={renaming}
                    onChange={(e) => setRenaming(e.target.value)}
                    onBlur={() => void saveTitle()}
                    onKeyDown={(e) => {
                      if (e.key === 'Enter') void saveTitle()
                      if (e.key === 'Escape') setRenaming(null)
                    }}
                  />
                ) : (
                  <h3 onDoubleClick={() => setRenaming(topic.title)}>{topic.title}</h3>
                )}
                <AuthorBadge author={topic.author} />
                {taskStats.total > 0 && (
                  <Badge tone={taskStats.done === taskStats.total ? 'success' : 'info'}>
                    <IconCheck size={12} />
                    {taskStats.done}/{taskStats.total}
                  </Badge>
                )}
                <div className="toolbar__spacer" />
                <button
                  type="button"
                  className="icon-btn"
                  onClick={() => setRenaming(topic.title)}
                  data-tip={t('notes.rename')}
                  aria-label={t('notes.rename')}
                >
                  <IconEdit size={14} />
                </button>
                <button
                  type="button"
                  className="icon-btn"
                  onClick={() => void removeTopic()}
                  data-tip={t('notes.deleteTopic')}
                  aria-label={t('notes.deleteTopic')}
                >
                  <IconTrash size={14} />
                </button>
              </header>

              {blocks.length === 0 && <EmptyState compact title={t('notes.topicEmpty')} />}

              <div className="notes__blocks">
                {blocks.map((block) => (
                  <BlockCard
                    key={block.id}
                    block={block}
                    onPatch={(body) => patchBlock(block.id, body)}
                    onDelete={() => void removeBlock(block.id)}
                  />
                ))}
              </div>

              <div className="notes__add">
                <button type="button" className="btn btn--sm" onClick={() => void addBlock('text')}>
                  <IconPlus size={13} />
                  {t('notes.addText')}
                </button>
                <button type="button" className="btn btn--sm" onClick={() => void addBlock('table')}>
                  <IconPlus size={13} />
                  {t('notes.addTable')}
                </button>
                <button type="button" className="btn btn--sm" onClick={() => void addBlock('task')}>
                  <IconPlus size={13} />
                  {t('notes.addTask')}
                </button>
              </div>
            </>
          )}
        </section>
      </div>
    </Modal>
  )
}

interface BlockProps {
  block: NoteBlock
  onPatch: (body: Parameters<typeof updateBlock>[1]) => Promise<void>
  onDelete: () => void
}

function BlockCard({ block, onPatch, onDelete }: BlockProps) {
  const { t, locale } = usePreferences()
  return (
    <article className={`note-block note-block--${block.kind}`}>
      <div className="note-block__meta">
        <AuthorBadge author={block.author} />
        <span title={formatDateTime(block.updated_at, locale)}>{formatRelative(block.updated_at, locale)}</span>
        <div className="toolbar__spacer" />
        <button
          type="button"
          className="icon-btn"
          onClick={onDelete}
          data-tip={t('notes.deleteBlock')}
          aria-label={t('notes.deleteBlock')}
        >
          <IconTrash size={13} />
        </button>
      </div>
      {block.kind === 'text' ? (
        <TextBlock block={block} onPatch={onPatch} />
      ) : block.kind === 'table' ? (
        <TableBlock block={block} onPatch={onPatch} />
      ) : (
        <TaskBlock block={block} onPatch={onPatch} />
      )}
    </article>
  )
}

function TextBlock({ block, onPatch }: Omit<BlockProps, 'onDelete'>) {
  const { t } = usePreferences()
  const text = typeof block.content.text === 'string' ? block.content.text : ''
  const [draft, setDraft] = useState<string | null>(text ? null : '')

  if (draft === null) {
    return (
      <div className="note-block__text" onDoubleClick={() => setDraft(text)}>
        <MiniMarkdown text={text} />
        <button type="button" className="btn btn--ghost btn--xs" onClick={() => setDraft(text)}>
          <IconEdit size={12} />
          {t('notes.edit')}
        </button>
      </div>
    )
  }
  return (
    <div className="note-block__editor">
      <textarea
        autoFocus
        rows={Math.max(4, draft.split('\n').length + 1)}
        value={draft}
        placeholder={t('notes.textPlaceholder')}
        onChange={(e) => setDraft(e.target.value)}
      />
      <div className="note-block__actions">
        <button
          type="button"
          className="btn btn--primary btn--sm"
          onClick={() => void onPatch({ content: { text: draft } }).then(() => setDraft(null))}
        >
          {t('notes.save')}
        </button>
        {text && (
          <button type="button" className="btn btn--ghost btn--sm" onClick={() => setDraft(null)}>
            {t('common.cancel')}
          </button>
        )}
      </div>
    </div>
  )
}

function TableBlock({ block, onPatch }: Omit<BlockProps, 'onDelete'>) {
  const { t } = usePreferences()
  const stored = useMemo(() => toTable(block.content), [block.content])
  const [draft, setDraft] = useState<TableContent>(stored)
  useEffect(() => setDraft(stored), [stored])
  const dirty = JSON.stringify(draft) !== JSON.stringify(stored)

  const setHeader = (c: number, v: string) =>
    setDraft((d) => ({ ...d, columns: d.columns.map((x, i) => (i === c ? v : x)) }))
  const setCell = (r: number, c: number, v: string) =>
    setDraft((d) => ({
      ...d,
      rows: d.rows.map((row, i) => (i === r ? row.map((x, j) => (j === c ? v : x)) : row)),
    }))
  const addRow = () => setDraft((d) => ({ ...d, rows: [...d.rows, d.columns.map(() => '')] }))
  const removeRow = (r: number) => setDraft((d) => ({ ...d, rows: d.rows.filter((_, i) => i !== r) }))
  const addColumn = () =>
    setDraft((d) => ({
      columns: [...d.columns, t('notes.column', { n: d.columns.length + 1 })],
      rows: d.rows.map((row) => [...row, '']),
    }))
  const removeColumn = (c: number) =>
    setDraft((d) =>
      d.columns.length <= 1
        ? d
        : { columns: d.columns.filter((_, i) => i !== c), rows: d.rows.map((row) => row.filter((_, i) => i !== c)) },
    )

  return (
    <div className="note-table">
      <div className="note-table__scroll">
        <table>
          <thead>
            <tr>
              {draft.columns.map((col, c) => (
                <th key={c}>
                  <div className="note-table__cell">
                    <input value={col} onChange={(e) => setHeader(c, e.target.value)} />
                    {draft.columns.length > 1 && (
                      <button
                        type="button"
                        className="icon-btn"
                        onClick={() => removeColumn(c)}
                        aria-label={t('notes.removeColumn')}
                        data-tip={t('notes.removeColumn')}
                      >
                        <IconTrash size={11} />
                      </button>
                    )}
                  </div>
                </th>
              ))}
              <th className="note-table__ctl" />
            </tr>
          </thead>
          <tbody>
            {draft.rows.map((row, r) => (
              <tr key={r}>
                {row.map((cell, c) => (
                  <td key={c}>
                    <input value={cell} onChange={(e) => setCell(r, c, e.target.value)} />
                  </td>
                ))}
                <td className="note-table__ctl">
                  <button
                    type="button"
                    className="icon-btn"
                    onClick={() => removeRow(r)}
                    aria-label={t('notes.removeRow')}
                    data-tip={t('notes.removeRow')}
                  >
                    <IconTrash size={11} />
                  </button>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      <div className="note-block__actions">
        <button type="button" className="btn btn--ghost btn--xs" onClick={addRow}>
          <IconPlus size={12} />
          {t('notes.addRow')}
        </button>
        <button type="button" className="btn btn--ghost btn--xs" onClick={addColumn}>
          <IconPlus size={12} />
          {t('notes.addColumn')}
        </button>
        {dirty && (
          <>
            <div className="toolbar__spacer" />
            <button type="button" className="btn btn--ghost btn--sm" onClick={() => setDraft(stored)}>
              {t('common.cancel')}
            </button>
            <button type="button" className="btn btn--primary btn--sm" onClick={() => void onPatch({ content: draft })}>
              {t('notes.save')}
            </button>
          </>
        )}
      </div>
    </div>
  )
}

function TaskBlock({ block, onPatch }: Omit<BlockProps, 'onDelete'>) {
  const { t } = usePreferences()
  const title = typeof block.content.title === 'string' ? block.content.title : ''
  const status: TaskStatus = block.status ?? 'todo'
  const [draft, setDraft] = useState<string | null>(null)

  function commit() {
    if (draft === null) return
    const next = draft.trim()
    setDraft(null)
    if (next && next !== title) void onPatch({ content: { title: next } })
  }

  return (
    <div className={`note-task is-${status}`}>
      <button
        type="button"
        className="note-task__check"
        aria-label={t('notes.status.done')}
        onClick={() => void onPatch({ status: status === 'done' ? 'todo' : 'done' })}
      >
        {status === 'done' && <IconCheck size={12} />}
      </button>
      {draft !== null ? (
        <input
          autoFocus
          value={draft}
          placeholder={t('notes.taskPlaceholder')}
          onChange={(e) => setDraft(e.target.value)}
          onBlur={commit}
          onKeyDown={(e) => {
            if (e.key === 'Enter') commit()
            if (e.key === 'Escape') setDraft(null)
          }}
        />
      ) : (
        <span className="note-task__title" onDoubleClick={() => setDraft(title)} title={t('notes.edit')}>
          {title}
        </span>
      )}
      <Badge tone={STATUS_TONE[status]} dot>
        {t(`notes.status.${status}` as MessageKey)}
      </Badge>
      <select
        className="note-task__status"
        value={status}
        onChange={(e) => void onPatch({ status: e.target.value as TaskStatus })}
      >
        {STATUSES.map((s) => (
          <option key={s} value={s}>
            {t(`notes.status.${s}` as MessageKey)}
          </option>
        ))}
      </select>
    </div>
  )
}
