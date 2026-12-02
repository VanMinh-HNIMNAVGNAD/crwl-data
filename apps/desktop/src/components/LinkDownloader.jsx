import { memo, useCallback, useState, useEffect, useMemo, useRef } from 'react'
import {
  IconDownload,
  IconClose,
  IconPaste,
  IconScissors,
  IconSubtitle,
  IconZip,
  IconVideo,
  IconAudio,
  IconCopy,
  IconSettings,
} from './Icons'
import { VIDEO_CONTAINER_OPTIONS, detectPlatform, validatePlatformUrl, getPlatform, isGenericShortenerUrl, safeThumbSrc, previewSrcOf } from '../constants'
import {
  extractMedia,
  cancelExtraction,
  cancelDownload,
  resolveShortUrl,
  startNativeDownload,
  createTaskId,
  downloadThumbnail,
  downloadSubtitle,
  downloadAlbumBatch,
  downloadDirectFile,
  onDownloadProgress,
  askForDownloadDirectory,
  getAlwaysAskDownloadDir,
} from '../services/api'
import { DownloadTaskList } from './DownloadProgressCard'
import LinkListEditor from './LinkListEditor'
import { useDownloadTasks } from '../hooks/useDownloadTasks'
import { useStableCallback } from '../hooks/useStableCallback'
import {
  MAX_BATCH_LINKS,
  analyzeLinkLines,
  cleanLinkText,
  extractLinks,
  isLikelyLink,
  linkKey,
  mergeLinks,
  newLinksOnly,
  normalizeLink,
} from '../utils/links'
import { describeError, errorText, previewCountOf, previewNote, shortenMiddle } from '../utils/messages'
import {
  concurrentFragmentsFor,
  downloadRefererFor,
  hasDownloadableContent,
  mediaNote,
  needsYtdlpDownload,
  noDownloadableContentReason,
  splitByDownloader,
} from '../utils/media'
import { checkTrimRange, containerNote, embedSubtitleLangs, optionLimits } from '../utils/downloadOptions'
import { errorToast, openFolderAction, savedToast } from '../utils/toasts'
import { insertTextAtCursor } from '../utils/textInput'

// Số tệp lỗi trong câu tổng kết của backend: "Đã tải 3 tệp ..., 2 tệp thất bại."
const failedCountOf = (message) => Number(/(\d+) tệp thất bại/.exec(message || '')?.[1] || 0)

// Danh sách lỗi từng mục, đặt sau nút "Chi tiết" thay vì nhồi vào câu thông báo
const formatFailures = (failures) =>
  failures
    .map(({ label, err }) => {
      const info = describeError(err)
      return `• ${label}: ${info.title}${info.detail ? `\n  ${info.detail}` : ''}`
    })
    .join('\n')

/**
 * Loại bỏ ký tự không hợp lệ và nguy hiểm trên Linux, ngăn chặn path traversal.
 */
function sanitizeFilenamePart(str, fallback = 'image') {
  if (!str || typeof str !== 'string') return fallback
  const cleaned = str
    .replace(/[/\0\\:*?"<>|;&$!`\n\r\t]/g, '_')
    .replace(/\.{2,}/g, '_')
    .trim()
    .replace(/^\.+|\.+$/g, '')
    .slice(0, 100)
    .trim()
  return cleaned || fallback
}

/**
 * Sinh danh sách item tải batch với filename unique cho mỗi media:
 * - Ưu tiên: title + media ID (ví dụ: image_12345.jpg)
 * - Nếu media ID không tồn tại: dùng cơ chế collision-safe (ví dụ: image_001.jpg)
 * - Đảm bảo mỗi selected media trong một batch phải có filename unique (không trùng lặp)
 * - Filename hợp lệ trên Linux, loại bỏ ký tự nguy hiểm, chống path traversal, extension đúng
 */
function generateBatchMediaFilenames(items, defaultReferer = null) {
  const usedNames = new Set()
  return items.map((img, idx) => {
    // 1. Xác định extension chuẩn
    let ext = (img.ext || '').toLowerCase().replace(/[^a-z0-9]/g, '')
    if (!ext && img.url) {
      const match = img.url.split('?')[0].match(/\.([a-zA-Z0-9]{3,4})$/)
      if (match) ext = match[1].toLowerCase()
    }
    if (!ext) ext = 'jpg'

    // 2. Làm sạch title và tách extension nếu title đã chứa
    let rawTitle = (img.title || 'image').trim()
    if (ext && rawTitle.toLowerCase().endsWith(`.${ext}`)) {
      rawTitle = rawTitle.slice(0, -(ext.length + 1))
    }
    const cleanTitle = sanitizeFilenamePart(rawTitle, 'image')

    // 3. Ưu tiên: title + media ID
    const rawId = img.id != null ? String(img.id).trim() : ''
    const cleanId = rawId ? sanitizeFilenamePart(rawId, '') : ''

    let baseName
    if (cleanId) {
      if (cleanTitle.endsWith(`_${cleanId}`) || cleanTitle === cleanId) {
        baseName = cleanTitle
      } else {
        baseName = `${cleanTitle}_${cleanId}`
      }
    } else {
      // Cơ chế collision-safe khi không có media ID
      const indexStr = String(idx + 1).padStart(3, '0')
      baseName = `${cleanTitle}_${indexStr}`
    }

    // 4. Đảm bảo 100% unique trong batch
    let candidate = `${baseName}.${ext}`
    let counter = 1
    while (usedNames.has(candidate)) {
      candidate = `${baseName}_${counter}.${ext}`
      counter++
    }
    usedNames.add(candidate)

    return {
      url: img.url,
      filename: candidate,
      referer: img.referer || defaultReferer || null,
    }
  })
}

// Các dòng/ô dưới đây được `memo`: trước đây mỗi sự kiện tiến trình tải vẽ lại toàn
// bộ khung kết quả (lưới album, danh sách nhiều link, danh sách định dạng) dù chúng
// không đổi — tải nhiều tệp cùng lúc là giao diện giật và CPU tăng vọt.

/** Một dòng định dạng (video / âm thanh) của kết quả tải đơn. */
const StreamRow = memo(function StreamRow({ stream, isBusy, onDownload }) {
  const isAudio = stream.streamType === 'audio'
  return (
    <div className="stream-row-item">
      <div className="stream-left-info">
        {isAudio ? (
          <IconAudio className="w-4 h-4 text-emerald-400" />
        ) : (
          <IconVideo className="w-4 h-4 text-blue-400" />
        )}
        <div className="stream-title-group">
          <span className="stream-quality-title">
            {stream.quality || (isAudio ? 'MP3 Audio' : 'Video Stream')}
          </span>
          <span className="stream-details-sub">
            {stream.format || (isAudio ? 'Âm thanh' : 'Video')}
            {stream.size ? ` • ${stream.size}` : ''}
            {stream.fps ? ` • ${stream.fps}` : ''}
            {stream.bitrate ? ` • ${stream.bitrate}` : ''}
          </span>
        </div>
      </div>

      <button
        type="button"
        className="stream-download-btn btn-success"
        onClick={() => onDownload(stream)}
        disabled={isBusy}
      >
        {isBusy ? (
          <>
            <span className="minimal-spinner" />
            <span>Đang tải...</span>
          </>
        ) : (
          <>
            <IconDownload className="w-3.5 h-3.5" />
            <span>Tải về</span>
          </>
        )}
      </button>
    </div>
  )
})

/** Một ô trong lưới album của kết quả tải đơn. */
const AlbumGridItem = memo(function AlbumGridItem({ img, isSelected, videoBadge, onToggle, onDownload }) {
  const thumbSrc = previewSrcOf(img)
  return (
    <div
      className={`album-item ${isSelected ? 'is-selected' : ''}`}
      onClick={() => onToggle(img.id)}
    >
      {thumbSrc ? (
        <img
          src={thumbSrc}
          alt=""
          className="album-img"
          loading="lazy"
          decoding="async"
          onError={(e) => {
            e.target.style.display = 'none'
          }}
        />
      ) : (
        <div className="album-img thumb-placeholder">
          <IconVideo className="w-5 h-5" />
        </div>
      )}
      {img.type === 'video' && (
        <span className="album-video-badge">
          <IconVideo className="w-3 h-3" />
          {videoBadge}
          {img.duration ? ` · ${img.duration}` : ''}
        </span>
      )}
      <input
        type="checkbox"
        className="album-checkbox"
        checked={isSelected}
        readOnly
      />
      <button
        type="button"
        className="album-download-btn"
        onClick={(e) => {
          e.stopPropagation()
          onDownload(img)
        }}
        title={img.type === 'video' ? 'Tải video này' : 'Tải ảnh này'}
      >
        <IconDownload className="w-3 h-3" />
      </button>
    </div>
  )
})

// Số ô album vẽ thêm mỗi lần (bội số của 3 cột)
const ALBUM_PAGE_SIZE = 120

/**
 * Lưới album của kết quả tải đơn, vẽ dần từng trang như lưới "Tải theo tài khoản".
 *
 * Bài viết trên trang web bất kỳ có thể trả về hàng trăm ảnh: trước đây mọi ô được
 * vẽ cùng lúc, mỗi ô một <img> lazy-load mà webview phải theo dõi ở mọi khung hình.
 * "Chọn tất cả" / tải vẫn áp dụng cho toàn bộ album, kể cả phần chưa vẽ.
 * Mỗi kết quả mới phải gắn `key` mới để lưới bắt đầu lại từ trang đầu.
 */
const AlbumGrid = memo(function AlbumGrid({ images, selected, videoOrder, onToggle, onDownload }) {
  const [limit, setLimit] = useState(ALBUM_PAGE_SIZE)
  const sentinelRef = useRef(null)
  const shown = images.length > limit ? images.slice(0, limit) : images
  const remaining = images.length - shown.length

  const showMore = useCallback(() => setLimit((current) => current + ALBUM_PAGE_SIZE), [])

  useEffect(() => {
    const el = sentinelRef.current
    if (!remaining || !el || typeof IntersectionObserver === 'undefined') return undefined
    const observer = new IntersectionObserver(
      (entries) => {
        if (entries.some((entry) => entry.isIntersecting)) showMore()
      },
      { root: el.closest('.pane-results-container'), rootMargin: '0px 0px 800px 0px' }
    )
    observer.observe(el)
    return () => observer.disconnect()
  }, [remaining, limit, showMore])

  return (
    <>
      <div className="album-grid">
        {shown.map((img) => (
          <AlbumGridItem
            key={img.id}
            img={img}
            isSelected={Boolean(selected[img.id])}
            videoBadge={videoOrder.total > 1 ? `${videoOrder.indexOf.get(img.id)}/${videoOrder.total}` : 'Video'}
            onToggle={onToggle}
            onDownload={onDownload}
          />
        ))}
      </div>
      {remaining > 0 && (
        <div className="profile-grid-more" ref={sentinelRef}>
          <button type="button" className="minimal-small-btn" onClick={showMore}>
            Hiện thêm {Math.min(ALBUM_PAGE_SIZE, remaining)} tệp (còn {remaining})
          </button>
        </div>
      )}
    </>
  )
})

/** Một dòng trong danh sách kết quả "Nhiều link". */
const BatchResultRow = memo(function BatchResultRow({ media, index, isSelected, isBusy, onToggle, onDownload }) {
  const thumbSrc = safeThumbSrc(media.thumbnail, media.highResThumbnail)
  return (
    <div
      className={`batch-row-item ${isSelected ? 'is-selected' : ''}`}
      onClick={() => onToggle(index)}
    >
      <input
        type="checkbox"
        checked={isSelected}
        onChange={() => onToggle(index)}
        onClick={(e) => e.stopPropagation()}
        aria-label={`Chọn ${media.title || 'liên kết'}`}
      />
      {thumbSrc ? (
        <img
          src={thumbSrc}
          alt=""
          className="batch-item-thumb"
          loading="lazy"
          decoding="async"
          onError={(e) => {
            e.target.style.display = 'none'
          }}
        />
      ) : (
        <div className="batch-item-thumb thumb-placeholder">
          <IconVideo className="w-3.5 h-3.5" />
        </div>
      )}
      <div className="batch-item-info">
        <span className="batch-item-title" title={media.title}>
          {media.title || 'Liên kết'}
        </span>
        <span className="batch-item-sub">
          {media.platform?.toUpperCase()}
          {media.duration ? ` • ${media.duration}` : ''}
        </span>
      </div>
      <button
        type="button"
        className="minimal-small-btn btn-success"
        onClick={(e) => {
          e.stopPropagation()
          onDownload(media)
        }}
        disabled={isBusy}
        title={media.streams?.length ? 'Tải định dạng tốt nhất' : 'Tải toàn bộ ảnh/video của bài vào một thư mục'}
      >
        <IconDownload className="w-3.5 h-3.5" />
        <span>{isBusy ? 'Đang tải...' : 'Tải về'}</span>
      </button>
    </div>
  )
})

const BATCH_PLACEHOLDER = `Dán một hoặc nhiều liên kết, mỗi link một dòng (tối đa ${MAX_BATCH_LINKS}).\nDán cả đoạn tin nhắn cũng được — link sẽ tự được tách và đánh số.`

function LinkDownloader({ onShowToast, dlOptions = {} }) {
  // Shared download options từ App level (persist qua localStorage)
  const {
    videoContainer = 'auto',
    accelerate = false,
    embedMetadata = true,
    embedThumbnail = false,
    useAria2c = false,
    onVideoContainerChange,
    onAccelerateChange,
    onEmbedMetadataChange,
    onEmbedThumbnailChange,
    onUseAria2cChange,
  } = dlOptions

  const [mode, setMode] = useState('single') // 'single' | 'batch'
  const [url, setUrl] = useState('')
  const [batchText, setBatchText] = useState('')
  // Kết quả phân tích của từng link trong khung "Nhiều link" (✓ / ✕ ở lề trái),
  // khoá theo linkKey để vẫn khớp khi người dùng chèn/xoá dòng khác.
  const [linkStatus, setLinkStatus] = useState({})
  // Ẩn hẳn danh sách link (chỉ còn thanh thống kê) để nhường chỗ cho kết quả. Tự bật
  // khi phân tích xong có kết quả, tự tắt khi danh sách link thay đổi.
  const [isLinkListHidden, setIsLinkListHidden] = useState(false)
  const batchInputRef = useRef(null)
  // Vừa tự chuyển từ "1 Liên kết" sang "Nhiều link": đặt con trỏ cuối danh sách để
  // lần dán (Ctrl+V) tiếp theo nối tiếp vào cuối thay vì chèn lên đầu.
  const focusBatchEndRef = useRef(false)
  const [isLoading, setIsLoading] = useState(false)
  const [batchProgress, setBatchProgress] = useState({ current: 0, total: 0 })

  // Kết quả sau khi phân tích
  const [singleMedia, setSingleMedia] = useState(null)
  const [batchMedias, setBatchMedias] = useState([])
  const [selectedBatchIds, setSelectedBatchIds] = useState({})
  const [streamFilter, setStreamFilter] = useState('all') // 'all' | 'full' | 'mute' | 'audio'
  const [selectedImages, setSelectedImages] = useState({})
  // Mỗi lượt tải một thẻ tiến trình riêng — tải song song không còn ghi đè nhau
  const {
    tasks: downloadTasks,
    startTask,
    updateTask,
    dismissTask,
    clearFinishedTasks,
    markCancelled,
    isCancelled,
    isSourceBusy,
    busyKeys,
  } = useDownloadTasks()
  const [userSelectedSubLang, setUserSelectedSubLang] = useState('')
  const selectedSubLang = userSelectedSubLang || singleMedia?.subtitles?.[0]?.lang || ''
  const cancelRef = useRef(false)         // chặn xử lý kết quả sau khi đã hủy
  const activeExtractTaskRef = useRef(null) // task đang chạy, để huỷ thật ở backend
  const [isCancelling, setIsCancelling] = useState(false)

  // Trimmer tool state — chỉ có nghĩa với tải đơn link
  const [isTrimmerOpen, setIsTrimmerOpen] = useState(false)
  const [trimStart, setTrimStart] = useState('')
  const [trimEnd, setTrimEnd] = useState('')
  const resetTrimmer = () => {
    setIsTrimmerOpen(false)
    setTrimStart('')
    setTrimEnd('')
  }

  // Advanced options UI state
  const [isOptionsOpen, setIsOptionsOpen] = useState(false)
  // embedSubs / SponsorBlock / tách chương chỉ dùng cho tải đơn (gắn với 1 video cụ thể)
  const [embedSubs, setEmbedSubs] = useState(false)
  const [sponsorBlock, setSponsorBlock] = useState(false)
  const [splitChapters, setSplitChapters] = useState(false)

  // Số mảnh HLS/DASH tải song song (xem concurrentFragmentsFor)
  const concurrentFragments = concurrentFragmentsFor(accelerate)

  // Mốc "Cắt đoạn" chỉ có tác dụng khi hộp cắt đang mở (xem handleDownloadStream)
  const trimCheck = useMemo(
    () => (isTrimmerOpen ? checkTrimRange(trimStart, trimEnd, singleMedia?.duration) : { ok: true, active: false }),
    [isTrimmerOpen, trimStart, trimEnd, singleMedia]
  )
  // Đang định cắt (kể cả mốc còn gõ sai) — trừ khi mốc trống / chỉ có mốc 0
  const isTrimming = isTrimmerOpen && !(trimCheck.ok && !trimCheck.active)
  // Tuỳ chọn nào không có tác dụng với kết quả đang mở, và vì sao
  const limits = useMemo(
    () => optionLimits(singleMedia, { trimming: isTrimming, videoContainer }),
    [singleMedia, isTrimming, videoContainer]
  )
  const batchLimits = useMemo(() => optionLimits(null, { videoContainer }), [videoContainer])
  const subLangsToEmbed = useMemo(
    () => embedSubtitleLangs(singleMedia?.subtitles, selectedSubLang),
    [singleMedia, selectedSubLang]
  )
  const subLangsLabel = useMemo(() => {
    const byLang = new Map((singleMedia?.subtitles || []).map((sub) => [sub.lang, sub.name || sub.lang]))
    return subLangsToEmbed.map((lang) => byLang.get(lang) || lang).join(', ')
  }, [singleMedia, subLangsToEmbed])
  const chapterCount = singleMedia?.chapters?.length || 0

  // Synchronous validation state computed from URL
  const trimmedUrl = url.trim()
  const syncValidation = useMemo(() => {
    if (!trimmedUrl) return { valid: true, status: 'empty', message: '' }
    const initial = validatePlatformUrl(trimmedUrl, null)
    if (!initial.valid) {
      return initial
    }
    if (initial.status === 'needs_resolve' || isGenericShortenerUrl(trimmedUrl)) {
      return { valid: true, status: 'needs_resolve', message: 'Đang kiểm tra chuyển hướng link...' }
    }
    const detected = initial.platform || detectPlatform(trimmedUrl)
    if (detected) {
      const pName = getPlatform(detected)?.name
      if (detected === 'movie') {
        return {
          valid: true,
          status: 'matched',
          platform: detected,
          message: `✓ Nhận diện: Phim / Web Media`,
        }
      }
      return {
        valid: true,
        status: 'matched',
        platform: detected,
        message: `✓ Hợp lệ: ${pName || detected}`,
      }
    } else {
      // URL hợp lệ nhưng không rõ nền tảng → vẫn cho phép thử
      return { valid: true, status: 'unknown', message: '🌐 Sẽ thử phân tích web media...' }
    }
  }, [trimmedUrl])

  const [asyncResolved, setAsyncResolved] = useState(null)

  useEffect(() => {
    if (syncValidation.status === 'needs_resolve') {
      let active = true
      const timer = setTimeout(async () => {
        try {
          const res = await resolveShortUrl(trimmedUrl)
          if (active && res.platform) {
            const pObj = getPlatform(res.platform)
            setAsyncResolved({
              url: trimmedUrl,
              valid: true,
              status: 'matched',
              platform: res.platform,
              resolvedUrl: res.resolvedUrl,
              message: res.isShortened
                ? `✓ Đã giải mã: ${pObj?.name || res.platform}`
                : `✓ Hợp lệ: ${pObj?.name || res.platform}`,
            })
          }
        } catch {
          if (active) {
            setAsyncResolved({ url: trimmedUrl, valid: true, status: 'manual', message: 'Liên kết cần phân tích trực tiếp' })
          }
        }
      }, 350)
      return () => {
        active = false
        clearTimeout(timer)
      }
    }
  }, [syncValidation.status, trimmedUrl])

  const isResolvedForCurrentUrl =
    syncValidation.status === 'needs_resolve' &&
    asyncResolved?.url === trimmedUrl

  const validationState = isResolvedForCurrentUrl ? asyncResolved : syncValidation
  const resolvedUrl =
    isResolvedForCurrentUrl && asyncResolved?.resolvedUrl
      ? asyncResolved.resolvedUrl
      : trimmedUrl


  // Trước đây danh sách bị cắt ngầm ở 10 link, dòng không hợp lệ / trùng nhau bị
  // bỏ qua mà người dùng không hề biết. Nay mỗi dòng được phân loại và đánh số.
  const batchAnalysis = useMemo(() => analyzeLinkLines(batchText, MAX_BATCH_LINKS), [batchText])
  const parsedBatchLinks = batchAnalysis.links
  const batchCounts = batchAnalysis.counts
  // Số link đã phân tích xong / bị lỗi trong danh sách hiện tại (thanh thống kê)
  const batchStatusCounts = useMemo(() => {
    const counts = { ok: 0, error: 0 }
    for (const row of batchAnalysis.rows) {
      const state = row.kind === 'link' ? linkStatus[row.key]?.state : null
      if (state === 'ok' || state === 'error') counts[state]++
    }
    return counts
  }, [batchAnalysis, linkStatus])

  const notifyLinksAdded = ({ added, skipped, switched = false }) => {
    const skippedNote = skipped > 0 ? `Bỏ qua ${skipped} link đã có trong danh sách.` : ''
    if (switched) {
      onShowToast?.({
        type: 'info',
        title: 'Đã chuyển sang chế độ Nhiều link',
        message: [`Đã thêm ${added} liên kết, mỗi link một dòng.`, skippedNote].filter(Boolean).join(' '),
      })
    } else if (added === 0 && skipped > 0) {
      onShowToast?.({ type: 'info', title: 'Liên kết đã có trong danh sách' })
    } else if (added > 1 || skipped > 0) {
      onShowToast?.({ type: 'info', title: `Đã thêm ${added} liên kết`, message: skippedNote })
    }
  }

  // Thêm link vào khung "Nhiều link" (tự bỏ link trùng); `fromSingle` = chuyển chế độ
  const addLinksToBatch = (links, { fromSingle = false } = {}) => {
    const { text, added, skipped } = mergeLinks(batchText, links)
    setBatchText(text)
    setIsLinkListHidden(false)
    if (fromSingle) {
      setMode('batch')
      focusBatchEndRef.current = true
    }
    notifyLinksAdded({ added, skipped, switched: fromSingle })
  }

  useEffect(() => {
    if (mode !== 'batch' || !focusBatchEndRef.current) return
    focusBatchEndRef.current = false
    const textarea = batchInputRef.current
    if (!textarea) return
    textarea.focus()
    textarea.setSelectionRange(textarea.value.length, textarea.value.length)
  }, [mode, batchText])

  const handlePaste = async (targetMode) => {
    let text
    try {
      text = await navigator.clipboard.readText()
    } catch {
      onShowToast?.({ type: 'info', title: 'Hãy dùng Ctrl+V để dán', message: 'Ứng dụng chưa được phép đọc bộ nhớ tạm.' })
      return
    }
    if (!text?.trim()) {
      onShowToast?.({ type: 'info', title: 'Bộ nhớ tạm đang trống' })
      return
    }
    const links = extractLinks(text)
    if (targetMode === 'single' && links.length <= 1) {
      setUrl(links[0] || text.trim())
      setAsyncResolved(null)
      return
    }
    if (links.length === 0) {
      onShowToast?.({ type: 'warning', title: 'Không tìm thấy liên kết nào trong bộ nhớ tạm' })
      return
    }
    addLinksToBatch(links, { fromSingle: targetMode === 'single' })
  }

  // Dán vào ô "1 Liên kết": nhiều link → tự chuyển sang khung "Nhiều link";
  // cả đoạn tin nhắn chứa một link → chỉ giữ lại link.
  const handleSingleInputPaste = (e) => {
    const pasted = e.clipboardData?.getData('text/plain') ?? ''
    const found = extractLinks(pasted)
    if (found.length === 0) return

    const input = e.currentTarget
    const replacesAll = input.selectionStart === 0 && input.selectionEnd === input.value.length
    const current = replacesAll ? '' : url.trim()
    const existing = isLikelyLink(current) ? [current] : []
    const { links } = newLinksOnly('', [...existing, ...found])

    if (links.length > 1) {
      e.preventDefault()
      addLinksToBatch(links, { fromSingle: true })
      return
    }
    if (existing.length > 0) {
      // Dán lại đúng link đang có: không nối thành "https://a...https://a..."
      e.preventDefault()
      onShowToast?.({ type: 'info', title: 'Liên kết này đã có trong ô nhập' })
      return
    }
    if (pasted.trim() !== found[0] || current) {
      e.preventDefault()
      setUrl(found[0])
      setAsyncResolved(null)
    }
  }

  const handleSingleExtract = async (e) => {
    e?.preventDefault()
    const targetUrl = (resolvedUrl || url).trim()
    if (!targetUrl) {
      onShowToast?.({ type: 'warning', title: 'Vui lòng nhập liên kết cần tải' })
      return
    }

    cancelRef.current = false
    setIsCancelling(false)
    setIsLoading(true)
    const taskId = createTaskId()
    activeExtractTaskRef.current = taskId
    try {
      const data = await extractMedia(targetUrl, null, taskId)
      if (!cancelRef.current && data) {
        setSingleMedia(data)
        setBatchMedias([])
        // Lựa chọn của kết quả TRƯỚC không được áp sang kết quả mới. Trước đây ảnh
        // được đánh dấu theo id (1, 2, 3...) nên album mới hiện sẵn các ô đã chọn và
        // "Tải ZIP" tải luôn những ảnh người dùng chưa hề chọn; mốc "Cắt đoạn" của
        // video trước cũng âm thầm cắt cụt video sau.
        setSelectedImages({})
        setUserSelectedSubLang('')
        resetTrimmer()
        // Tab lọc của kết quả trước không áp sang kết quả mới: đang ở "Âm thanh" (vừa tải
        // MP3) mà dán link .m3u8 thì danh sách mới chỉ hiện MP3, trông như app không
        // nhận ra video.
        setStreamFilter('all')
        onShowToast?.(
          hasDownloadableContent(data)
            ? {
                type: 'success',
                title: 'Đã phân tích xong',
                message: shortenMiddle(data.title || 'Chọn định dạng bên dưới để tải về', 72),
              }
            : // Trang DRM / player mã hoá: trước đây vẫn báo "Đã phân tích xong" màu xanh
              { type: 'warning', title: 'Không tìm được nguồn tải', message: noDownloadableContentReason(data) }
        )
      }
    } catch (err) {
      if (!cancelRef.current) {
        onShowToast?.(errorToast(err, { title: 'Không phân tích được liên kết' }))
      }
    } finally {
      if (cancelRef.current) onShowToast?.({ type: 'info', title: 'Đã huỷ phân tích liên kết' })
      activeExtractTaskRef.current = null
      setIsLoading(false)
      setIsCancelling(false)
    }
  }

  const handleBatchExtract = async (e) => {
    e?.preventDefault()
    const links = parsedBatchLinks
    if (links.length === 0) {
      onShowToast?.({
        type: 'warning',
        title: 'Chưa có liên kết hợp lệ nào',
        message: 'Dán mỗi liên kết một dòng, ví dụ https://...',
      })
      return
    }

    cancelRef.current = false
    setIsCancelling(false)
    setIsLoading(true)
    setLinkStatus({})
    // Hiện lại danh sách để theo dõi ✓ / ✕ của từng link trong lúc phân tích
    setIsLinkListHidden(false)
    setBatchProgress({ current: 0, total: links.length })

    const results = []
    const failures = []
    const markLink = (key, status) => setLinkStatus((prev) => ({ ...prev, [key]: status }))

    for (let i = 0; i < links.length && !cancelRef.current; i++) {
      const link = links[i]
      const key = linkKey(link)
      setBatchProgress({
        current: i + 1,
        total: links.length,
      })
      markLink(key, { state: 'running' })

      const linkTaskId = createTaskId()
      activeExtractTaskRef.current = linkTaskId
      try {
        // Link thiếu "https://" chỉ được bổ sung khi gửi đi, nội dung khung nhập giữ nguyên
        const item = await extractMedia(normalizeLink(link), null, linkTaskId)
        if (cancelRef.current) break
        // Không có dữ liệu cũng là lỗi — trước đây link đó lặng lẽ biến mất khỏi kết quả
        if (!item) throw new Error('Không tìm thấy dữ liệu phương tiện từ liên kết này')
        // Có kết quả nhưng không có luồng / tệp nào (trang DRM...): trước đây được đánh ✓
        // kèm nút "Tải về" mà bấm vào chỉ nhận lỗi.
        if (!hasDownloadableContent(item)) throw new Error(noDownloadableContentReason(item))
        results.push(item)
        markLink(key, { state: 'ok', note: item.title || '' })
      } catch (err) {
        if (cancelRef.current) break
        const info = describeError(err, { title: 'Không phân tích được' })
        console.warn(`[Batch] Không phân tích được ${link}:`, errorText(err))
        failures.push({ label: `Link #${i + 1} (${link})`, err })
        markLink(key, { state: 'error', note: info.title })
      } finally {
        activeExtractTaskRef.current = null
      }
    }

    const cancelled = cancelRef.current
    if (cancelled) {
      // Link đang chạy dở lúc bấm Huỷ không còn "đang phân tích" nữa
      setLinkStatus((prev) =>
        Object.fromEntries(Object.entries(prev).filter(([, status]) => status.state !== 'running'))
      )
    }
    setIsLoading(false)
    setIsCancelling(false)
    setBatchProgress({ current: 0, total: 0 })

    if (results.length > 0) {
      setBatchMedias(results)
      setSelectedBatchIds({})
      setSingleMedia(null)
      // Thu danh sách link lại để phần kết quả có đủ chỗ (link lỗi vẫn đếm ở thanh thống kê)
      setIsLinkListHidden(true)
    }

    if (cancelled) {
      onShowToast?.({
        type: 'info',
        title: 'Đã huỷ phân tích',
        message: results.length > 0 ? `Giữ lại ${results.length} kết quả đã phân tích xong.` : '',
      })
    } else if (failures.length === 0) {
      onShowToast?.({ type: 'success', title: `Đã phân tích xong ${results.length}/${links.length} liên kết` })
    } else {
      const first = describeError(failures[0].err)
      onShowToast?.({
        type: results.length > 0 ? 'warning' : 'error',
        title:
          results.length > 0
            ? `Đã phân tích ${results.length}/${links.length} liên kết`
            : 'Không phân tích được liên kết nào',
        message: `${failures.length} link lỗi (đánh dấu ✕ trong danh sách link) — ${first.title}.`,
        detail: formatFailures(failures),
      })
    }
  }

  // Hủy giải mã đang chạy — kill luôn tiến trình yt-dlp/gallery-dl phía Python,
  // không chỉ bỏ qua kết quả như trước.
  const handleCancelExtract = async () => {
    cancelRef.current = true
    setIsCancelling(true)
    const taskId = activeExtractTaskRef.current
    // Kết quả huỷ được báo ở chính lượt phân tích khi nó dừng hẳn (lượt nhiều link
    // còn báo kèm số link đã xong) — tránh hai thông báo chồng nhau.
    if (taskId) await cancelExtraction(taskId)
  }

  // Chế độ "Hỏi trước khi tải": undefined = dùng thư mục mặc định, null = người dùng bỏ chọn
  const pickTargetDir = async (cancelMsg) => {
    if (!getAlwaysAskDownloadDir()) return undefined
    try {
      const dir = await askForDownloadDirectory()
      if (!dir) {
        onShowToast?.({ type: 'info', title: cancelMsg })
        return null
      }
      return dir
    } catch (err) {
      onShowToast?.(errorToast(err, { title: 'Không chọn được thư mục lưu' }))
      return null
    }
  }

  // Hủy một tác vụ tải và xoá sạch tệp dở dang của nó
  const handleCancelDownload = useStableCallback(async (taskId) => {
    if (!taskId) return
    markCancelled(taskId)
    try {
      await cancelDownload(taskId)
      updateTask(taskId, {
        percent: 0,
        speed: '',
        eta: '',
        status: 'cancelled',
        phase: 'Đã hủy tải xuống',
        message: 'Đã hủy tải xuống và xoá sạch tệp dở dang',
      })
      onShowToast?.({ type: 'info', title: 'Đã huỷ tải', message: 'Các tệp tải dở đã được xoá.' })
    } catch (err) {
      console.error('Cancel download error:', err)
    }
  })

  const isCancelError = (taskId, msg) =>
    isCancelled(taskId) || msg.includes('cancelled') || msg.includes('hủy') || msg.includes('huỷ') || msg.includes('abort')

  // Kết thúc một tác vụ bằng lỗi — phân biệt "đã huỷ" với lỗi thật. Thẻ tiến trình
  // giữ nguyên văn lỗi (xem được qua "Chi tiết"), toast chỉ hiện câu ngắn gọn.
  const reportTaskError = (taskId, err, failedTitle = 'Tải thất bại') => {
    const errMsg = errorText(err, failedTitle)
    if (isCancelError(taskId, errMsg)) {
      updateTask(taskId, {
        percent: 0,
        speed: '',
        eta: '',
        status: 'cancelled',
        phase: 'Đã hủy tải xuống',
        message: 'Đã hủy tải xuống và xoá sạch tệp dở dang',
      })
      return
    }
    updateTask(taskId, (prev) => ({
      ...(prev || {}),
      speed: '',
      eta: '',
      status: 'error',
      phase: failedTitle,
      message: errMsg,
    }))
    onShowToast?.(errorToast(errMsg, { title: failedTitle }))
  }

  const streamSourceKey = (media, stream) =>
    `stream:${media?.id || media?.originalUrl || ''}:${stream?.formatId || stream?.quality || 'stream'}`

  // Tải stream video/audio đơn
  const handleDownloadStream = async (stream, media = singleMedia) => {
    if (!media) return
    if (!media.originalUrl && !stream?.url) {
      onShowToast?.({ type: 'error', title: 'Không có nguồn tải', message: 'Liên kết này không chứa tệp tải về được.' })
      return
    }
    // Cắt đoạn / SponsorBlock / tách chương chỉ áp dụng cho kết quả tải đơn đang mở.
    // "Cắt đoạn" chỉ áp dụng khi hộp cắt đang mở: đóng hộp lại là tải nguyên video
    // (trước đây mốc đã nhập vẫn âm thầm được dùng dù hộp đã đóng).
    const isSingle = media === singleMedia
    const useTrim = isSingle && isTrimmerOpen && trimCheck.active
    if (isSingle && isTrimmerOpen && !trimCheck.ok) {
      onShowToast?.({ type: 'warning', title: 'Mốc cắt đoạn chưa đúng', message: trimCheck.error })
      return
    }

    const targetDir = await pickTargetDir('Đã huỷ tải vì chưa chọn thư mục lưu')
    if (targetDir === null) return

    const taskId = createTaskId()
    startTask(taskId, {
      title: media.title || stream.quality || 'Video',
      sourceKey: streamSourceKey(media, stream),
      progress: { percent: 0, speed: '', eta: '', status: 'preparing', phase: 'Đang chuẩn bị tải...' },
    })

    let unlisten = null
    try {
      const isAudioOnly = stream.streamType === 'audio'
      const isMute = stream.streamType === 'mute'

      try {
        // Chỉ nhận sự kiện của đúng tác vụ này
        unlisten = await onDownloadProgress((payload) => updateTask(taskId, payload), taskId)
      } catch (e) {
        console.warn('Cannot attach progress listener:', e)
      }

      // Với các nền tảng mạng xã hội có extractor chuẩn, luôn dùng URL bài viết gốc + formatId
      // để yt-dlp sử dụng đầy đủ cookies, referer và session đăng nhập, tránh lỗi 403 Forbidden.
      // Ngoại lệ: stream do engine KHÁC yt-dlp tìm ra (Story, gallery-dl, sniffer, web scraper)
      // — yt-dlp đã không đọc được trang gốc (vd. không hỗ trợ Facebook Story) nên phải tải
      // thẳng URL tệp của stream.
      const fid = stream.formatId || ''
      const isNonYtdlpStream =
        media.isStory ||
        fid === 'original_video' ||
        fid.startsWith('story_video_') ||
        fid.startsWith('sniff_') ||
        fid.startsWith('web_video_')
      const isDirectStreamOnly =
        !media.originalUrl ||
        media.platform === 'movie' ||
        media.platform === 'generic' ||
        isNonYtdlpStream ||
        Boolean(stream.url && (stream.url.includes('.m3u8') || stream.url.includes('.mpd')))

      const downloadUrl = isDirectStreamOnly && stream.url ? stream.url : (media.originalUrl || stream.url)
      const downloadFormatId = isDirectStreamOnly && stream.url ? null : (stream.formatId || null)

      const res = await startNativeDownload({
        url: downloadUrl,
        formatId: downloadFormatId,
        isAudio: isAudioOnly,
        isMute: isMute,
        // Luồng tìm thấy bên trong một trang (trang phim) cần Referer là trang đó
        referer: downloadRefererFor(media),
        // Mốc đã kiểm tra, tính bằng giây (xem checkTrimRange)
        startTime: (useTrim && trimCheck.startTime) || undefined,
        endTime: (useTrim && trimCheck.endTime) || undefined,
        title: media.title,
        destDir: targetDir,
        // Ô bị khoá (video không có phụ đề / chương, không phải YouTube, đang cắt đoạn)
        // thì không gửi đi dù trước đó đã tick
        embedSubs: isSingle && embedSubs && !limits.embedSubs,
        embedSubLangs: isSingle ? subLangsToEmbed : [],
        embedMetadata: embedMetadata,
        embedThumbnail: embedThumbnail,
        sponsorBlock: isSingle && sponsorBlock && !limits.sponsorBlock,
        splitChapters: isSingle && splitChapters && !limits.splitChapters && !isAudioOnly,
        useAria2c,
        concurrentFragments,
        // Container video không thể áp dụng cho stream audio/MP3.
        videoFormat: !isAudioOnly && videoContainer !== 'auto' ? videoContainer : undefined,
        taskId,
        platform: media.platform,
      })

      if (res?.success) {
        updateTask(taskId, {
          percent: 100,
          speed: '',
          eta: '',
          status: 'completed',
          phase: 'Hoàn tất',
          filePath: res.file_path,
          fileName: res.file_name,
        })
        onShowToast?.(savedToast(res.file_path, { name: res.file_name }))
      }
    } catch (err) {
      reportTaskError(taskId, err, stream?.streamType === 'audio' ? 'Tải âm thanh thất bại' : 'Tải video thất bại')
    } finally {
      // Gỡ listener trong mọi trường hợp — trước đây khi tải lỗi listener bị rò rỉ,
      // tích lũy dần và làm thanh tiến trình nhảy loạn ở các lần tải sau.
      if (typeof unlisten === 'function') unlisten()
    }
  }

  // Tải thumbnail
  const handleDownloadThumbnail = async () => {
    if (!singleMedia) return
    const targetDir = await pickTargetDir('Đã huỷ lưu ảnh bìa vì chưa chọn thư mục')
    if (targetDir === null) return
    onShowToast?.({ type: 'info', title: 'Đang tải ảnh bìa...' })

    let firstError = null
    if (singleMedia.originalUrl) {
      try {
        const res = await downloadThumbnail({
          url: singleMedia.originalUrl,
          title: singleMedia.title,
          destDir: targetDir,
        })
        onShowToast?.(savedToast(res?.file_path, { title: 'Đã lưu ảnh bìa', name: res?.file_name }))
        return
      } catch (err) {
        firstError = err
      }
    }

    // yt-dlp không đọc được trang gốc (bài ảnh Instagram, story, kết quả của
    // gallery-dl...) trong khi app đang hiển thị sẵn ảnh bìa: tải thẳng ảnh đó.
    const shownThumb = safeThumbSrc(singleMedia.highResThumbnail, singleMedia.thumbnail)
    if (shownThumb) {
      try {
        const res = await downloadDirectFile({
          url: shownThumb,
          filename: `${sanitizeFilenamePart(singleMedia.title || 'thumbnail', 'thumbnail')}_thumbnail`,
          referer: singleMedia.originalUrl,
          destDir: targetDir,
          platform: singleMedia.platform,
        })
        onShowToast?.(savedToast(res?.file_path, { title: 'Đã lưu ảnh bìa', name: res?.file_name }))
        return
      } catch (err) {
        firstError = firstError || err
      }
    }
    onShowToast?.(
      firstError
        ? errorToast(firstError, { title: 'Không tải được ảnh bìa' })
        : { type: 'error', title: 'Không tìm thấy ảnh bìa để tải' }
    )
  }

  // Tải phụ đề
  const handleDownloadSubtitle = async (sub) => {
    if (!singleMedia) return
    const targetDir = await pickTargetDir('Đã huỷ lưu phụ đề vì chưa chọn thư mục')
    if (targetDir === null) return
    try {
      onShowToast?.({ type: 'info', title: `Đang tải phụ đề ${sub.name || sub.lang}...` })
      const res = await downloadSubtitle({
        url: singleMedia.originalUrl,
        lang: sub.lang,
        format: sub.ext,
        title: singleMedia.title,
        destDir: targetDir,
      })
      if (res?.file_name) {
        onShowToast?.(savedToast(res.file_path, { title: 'Đã lưu phụ đề', name: res.file_name }))
      }
    } catch (err) {
      onShowToast?.(errorToast(err, { title: 'Không tải được phụ đề' }))
    }
  }

  // Tải ảnh album đơn lẻ
  const handleDownloadImage = async (img) => {
    const targetDir = await pickTargetDir('Đã huỷ tải vì chưa chọn thư mục lưu')
    if (targetDir === null) return

    const kind = img.type === 'video' ? 'video' : 'ảnh'
    const taskId = createTaskId()
    startTask(taskId, {
      title: img.title || (img.type === 'video' ? 'Video' : 'Ảnh'),
      sourceKey: `image:${img.id}`,
      progress: { percent: 0, speed: '', eta: '', status: 'downloading', phase: `Đang tải ${kind}...`, isIndeterminate: true },
    })

    let unlisten = null
    try {
      try {
        unlisten = await onDownloadProgress((payload) => updateTask(taskId, payload), taskId)
      } catch (e) {
        console.warn('Cannot attach progress listener:', e)
      }

      const pageReferer = singleMedia?.referer || singleMedia?.originalUrl
      let res
      if (needsYtdlpDownload(img)) {
        // Video nhúng (YouTube, Vimeo...) / luồng HLS: curl chỉ tải được TỆP, trước đây
        // bấm tải luôn nhận lỗi "nội dung là trang web HTML".
        res = await startNativeDownload({
          url: img.url,
          title: img.title || singleMedia?.title,
          destDir: targetDir,
          referer: pageReferer || undefined,
          embedMetadata,
          embedThumbnail,
          useAria2c,
          concurrentFragments,
          videoFormat: videoContainer !== 'auto' ? videoContainer : undefined,
          taskId,
          platform: singleMedia?.platform,
        })
      } else {
        const generated = generateBatchMediaFilenames([img], pageReferer)
        const filename = generated[0]?.filename || `${sanitizeFilenamePart(img.title || 'photo')}.${img.ext || 'jpg'}`
        res = await downloadDirectFile({
          url: img.url,
          filename,
          destDir: targetDir,
          referer: pageReferer,
          platform: singleMedia?.platform,
          taskId,
        })
      }
      if (res?.file_name || res?.success) {
        updateTask(taskId, {
          percent: 100,
          speed: '',
          eta: '',
          status: 'completed',
          phase: 'Hoàn tất',
          filePath: res.file_path,
          fileName: res.file_name,
          message: res.message,
        })
        const previews = previewCountOf(res.message)
        onShowToast?.(
          savedToast(res.file_path, {
            type: previews > 0 ? 'warning' : 'success',
            title: img.type === 'video' ? 'Đã tải xong video' : previews > 0 ? 'Đã lưu bản xem trước' : 'Đã lưu ảnh',
            name: res.file_name,
            message: previewNote(previews) || undefined,
          })
        )
      }
    } catch (err) {
      reportTaskError(taskId, err, img.type === 'video' ? 'Tải video thất bại' : 'Tải ảnh thất bại')
    } finally {
      if (typeof unlisten === 'function') unlisten()
    }
  }

  // Bài đăng nhiều video (vd. 1 tweet 3 video) dùng chung link bài viết, nhưng mỗi
  // video có URL file riêng → đưa vào lưới để tải được TỪNG video.
  const albumImages = useMemo(
    () =>
      (singleMedia?.images || []).filter(
        (img) =>
          img.type === 'image' ||
          img.type === 'gif' ||
          (img.type === 'video' && singleMedia?.type === 'album')
      ),
    [singleMedia]
  )
  const albumVideoOrder = useMemo(() => {
    const videos = albumImages.filter((img) => img.type === 'video')
    return { total: videos.length, indexOf: new Map(videos.map((img, i) => [img.id, i + 1])) }
  }, [albumImages])
  const selectedImageCount = useMemo(
    () => Object.values(selectedImages).filter(Boolean).length,
    [selectedImages]
  )
  const isAlbumBusy = isSourceBusy('album')
  const isBatchZipBusy = isSourceBusy('batch-zip')

  // Danh tính cố định cho các ô / dòng đã memo
  const handleStreamDownload = useStableCallback((stream) => handleDownloadStream(stream))
  const handleImageDownload = useStableCallback(handleDownloadImage)
  const handleToggleImage = useCallback((id) => {
    setSelectedImages((prev) => ({ ...prev, [id]: !prev[id] }))
  }, [])

  const handleToggleSelectAllImages = () => {
    if (selectedImageCount === albumImages.length) {
      setSelectedImages({})
    } else {
      const all = {}
      albumImages.forEach((img) => {
        all[img.id] = true
      })
      setSelectedImages(all)
    }
  }

  // Tải nhiều tệp vào CÙNG một thư mục album qua nhiều bước: tệp tải thẳng bằng curl
  // (một lượt), các mục cần yt-dlp (video nhúng, luồng HLS, video của bài) lần lượt
  // từng mục, rồi nén ZIP nếu cần. Một mục lỗi (link hết hạn, video bị chặn...) không
  // làm hỏng cả lượt: lỗi được gom lại để báo ở cuối. Trả về null nếu đã bị huỷ.
  const downloadIntoAlbum = async ({ taskId, albumName, targetDir, fileItems, ytdlpItems, asZip, platform }) => {
    const failures = []
    let failedCount = 0
    // Ảnh gốc đã bị xoá khỏi máy chủ nguồn, được thay bằng bản xem trước
    let previewCount = 0
    const totalUnits = fileItems.length + ytdlpItems.length
    const share = asZip ? 90 : 100
    let completed = 0

    // Tạo thư mục album trước: mọi bước sau cùng ghi vào đó (backend nhớ theo taskId)
    const prepRes = await downloadAlbumBatch({ items: [], albumName, destDir: targetDir, asZip: false, taskId, platform })
    const albumFolder = prepRes?.file_path
    if (!albumFolder) throw new Error('Không tạo được thư mục album để tải')

    if (fileItems.length > 0) {
      // "completed"/"error" của riêng bước này chưa phải kết cục của cả lượt
      const stepUnlisten = await onDownloadProgress((payload) => {
        const stepPercent = Math.min(100, Math.max(0, Number(payload?.percent) || 0))
        const stepDone = payload?.status === 'completed' || payload?.status === 'error'
        updateTask(taskId, {
          ...payload,
          percent: (stepPercent / 100) * (fileItems.length / totalUnits) * share,
          status: stepDone ? 'downloading' : payload?.status,
          filePath: undefined,
        })
      }, taskId)
      try {
        const fileRes = await downloadAlbumBatch({
          items: fileItems,
          albumName,
          destDir: targetDir,
          albumDir: albumFolder,
          asZip: false,
          taskId,
          platform,
        })
        const failedFiles = failedCountOf(fileRes?.message)
        previewCount = previewCountOf(fileRes?.message)
        if (failedFiles > 0) {
          failedCount += failedFiles
          failures.push({ label: `${failedFiles} tệp`, err: 'Liên kết có thể đã hết hạn hoặc bị chặn.' })
        }
      } catch (err) {
        if (isCancelError(taskId, errorText(err, ''))) throw err
        failedCount += fileItems.length
        failures.push({ label: `${fileItems.length} tệp`, err })
      } finally {
        stepUnlisten()
      }
      completed = fileItems.length
    }

    for (let index = 0; index < ytdlpItems.length; index++) {
      if (isCancelled(taskId)) return null
      const item = ytdlpItems[index]
      const subTaskId = `${taskId}_video_${index}`
      let subUnlisten = null
      try {
        subUnlisten = await onDownloadProgress((payload) => {
          // Quy về phần trăm của cả lượt và không để "completed"/"error" của một video
          // làm thẻ báo xong (ẩn nút Huỷ) khi các video sau vẫn đang tải.
          const videoPercent = Math.min(100, Math.max(0, Number(payload?.percent) || 0))
          const finishedOne = payload?.status === 'completed' || payload?.status === 'error'
          updateTask(taskId, {
            ...payload,
            percent: ((completed + videoPercent / 100) / totalUnits) * share,
            // ETA của riêng một video không phải ETA của cả lượt: để trống cho
            // useDownloadTasks ước tính theo phần trăm tổng.
            eta: '',
            status: finishedOne || payload?.status === 'processing' ? 'downloading' : payload?.status,
            filePath: undefined,
            isIndeterminate: false,
            phase: `Đang tải video [${index + 1}/${ytdlpItems.length}]...`,
          })
        }, subTaskId)
        if (!item.url) throw new Error(`Mục ${index + 1} không có URL gốc để tải`)
        const videoRes = await startNativeDownload({
          url: item.url,
          title: item.title || `media_${index + 1}`,
          destDir: albumFolder,
          referer: item.referer || undefined,
          embedMetadata,
          embedThumbnail,
          useAria2c,
          concurrentFragments,
          videoFormat: videoContainer !== 'auto' ? videoContainer : undefined,
          taskId: subTaskId,
          platform: item.platform || platform,
        })
        if (!videoRes?.success) {
          throw new Error(videoRes?.message || `Không tải được video thứ ${index + 1}`)
        }
      } catch (err) {
        if (isCancelError(taskId, errorText(err, ''))) throw err
        failedCount++
        failures.push({ label: item.title || `Video ${index + 1}`, err })
      } finally {
        if (typeof subUnlisten === 'function') subUnlisten()
        completed++
        updateTask(taskId, (prev) => ({
          ...(prev || {}),
          percent: Math.round((completed / totalUnits) * share),
          status: 'downloading',
          phase: `Đã xử lý ${completed}/${totalUnits} tệp`,
        }))
      }
    }

    if (isCancelled(taskId)) return null
    if (!asZip) {
      if (totalUnits > 0 && failedCount >= totalUnits) {
        throw new Error(`Không tải được tệp nào. (Chi tiết: ${errorText(failures[0]?.err)})`)
      }
      const ok = totalUnits - failedCount
      return {
        res: {
          success: true,
          file_path: albumFolder,
          file_name: albumFolder.split(/[\\/]/).pop() || albumName,
          message: [
            failedCount > 0
              ? `Đã tải ${ok} tệp vào thư mục album, ${failedCount} tệp thất bại.`
              : `Đã tải thành công ${ok} tệp vào thư mục album!`,
            previewNote(previewCount),
          ]
            .filter(Boolean)
            .join(' '),
        },
        failures,
        failedCount,
      }
    }

    updateTask(taskId, { percent: 92, speed: '', eta: '', status: 'processing', phase: 'Đang nén các tệp đã tải...' })
    let res
    try {
      res = await downloadAlbumBatch({ items: [], albumName, destDir: targetDir, albumDir: albumFolder, asZip: true, taskId, platform })
    } catch (err) {
      // Không mục nào tải được: báo nguyên nhân thật của mục đầu tiên
      if (failures.length > 0 && !isCancelError(taskId, errorText(err, ''))) {
        throw new Error(`Không tải được mục nào để nén ZIP. (Chi tiết: ${errorText(failures[0].err)})`, { cause: err })
      }
      throw err
    }
    if (res?.success === false) throw new Error(res.message || 'Nén ZIP thất bại')
    return { res, failures, failedCount, previewCount }
  }

  // Tải trực tiếp các tệp ảnh/video của MỘT bài đăng vào thư mục riêng (hoặc nén ZIP)
  const downloadMediaFiles = async ({ media, items: itemsToDownload, asZip, albumName: customAlbumName, sourceKey }) => {
    const targetDir = await pickTargetDir('Đã huỷ vì chưa chọn thư mục lưu')
    if (targetDir === null) return

    const taskId = createTaskId()
    startTask(taskId, {
      title: `${asZip ? 'Nén ZIP' : 'Tải'}: ${itemsToDownload.length} tệp`,
      sourceKey,
      progress: {
        percent: 0,
        speed: '',
        eta: '',
        status: 'preparing',
        phase: `Chuẩn bị tải ${itemsToDownload.length} tệp...`,
      },
    })

    // Trang chứa bài viết: máy chủ ảnh hay chặn tải khi thiếu Referer đúng trang
    const pageReferer = media?.referer || media?.originalUrl
    const { direct, viaYtdlp } = splitByDownloader(itemsToDownload)
    let unlisten = null
    try {
      if (viaYtdlp.length > 0) {
        // Album có video nhúng / luồng HLS: trước đây CẢ album đi qua curl và các mục
        // đó luôn hỏng. Nay tệp thẳng đi curl, phần còn lại đi yt-dlp, chung một thư mục.
        const outcome = await downloadIntoAlbum({
          taskId,
          albumName: customAlbumName,
          targetDir,
          fileItems: generateBatchMediaFilenames(
            direct.map((img) => ({ ...img, referer: pageReferer })),
            pageReferer
          ),
          ytdlpItems: viaYtdlp.map((img, i) => ({
            url: img.url,
            title: img.title || (viaYtdlp.length > 1 ? `${media?.title || 'video'} (video ${i + 1})` : media?.title),
            referer: pageReferer,
          })),
          asZip,
          platform: media?.platform,
        })
        if (!outcome) return
        const { res, failures, failedCount, previewCount } = outcome
        const total = itemsToDownload.length
        const failureDetail = failedCount > 0 ? formatFailures(failures) : ''
        const note = previewNote(previewCount)
        updateTask(taskId, {
          percent: 100,
          speed: '',
          eta: '',
          status: 'completed',
          phase: 'Hoàn tất',
          filePath: res?.file_path,
          fileName: res?.file_name,
          // Lượt ZIP: thông báo của bước nén không biết bước tải ảnh đã thay bản xem trước
          message: note && !String(res?.message || '').includes(note) ? `${res?.message || ''} ${note}`.trim() : res?.message,
          detail: failureDetail,
        })
        onShowToast?.({
          ...savedToast(res?.file_path, {
            type: failedCount > 0 || note ? 'warning' : 'success',
            title: failedCount > 0 ? `Đã tải ${total - failedCount}/${total} tệp` : asZip ? 'Đã nén ZIP xong' : `Đã tải xong ${total} tệp`,
            name: res?.file_name,
            message:
              failedCount > 0
                ? `${describeError(failures[0].err).title}. Bấm "Chi tiết" để xem từng tệp lỗi.`
                : note || undefined,
          }),
          detail: failureDetail,
        })
        return
      }

      try {
        unlisten = await onDownloadProgress((payload) => updateTask(taskId, payload), taskId)
      } catch (e) {
        console.warn('Cannot attach progress listener:', e)
      }

      const itemsPayload = generateBatchMediaFilenames(
        itemsToDownload.map((img) => ({
          ...img,
          referer: pageReferer,
        })),
        pageReferer
      )
      const res = await downloadAlbumBatch({
        items: itemsPayload,
        albumName: customAlbumName,
        destDir: targetDir,
        asZip: asZip,
        taskId,
        platform: media?.platform,
      })
      if (res && res.success === false) {
        // Tải xong nhưng nén ZIP hỏng — báo đúng thay vì "Hoàn tất".
        updateTask(taskId, {
          percent: 100,
          speed: '',
          eta: '',
          status: 'error',
          phase: 'Nén ZIP thất bại',
          filePath: res.file_path,
          message: res.message,
        })
        onShowToast?.({ ...errorToast(res.message, { title: 'Nén ZIP thất bại' }), action: openFolderAction(res.file_path) })
        return
      }

      updateTask(taskId, {
        percent: 100,
        speed: '',
        eta: '',
        status: 'completed',
        phase: 'Hoàn tất',
        filePath: res?.file_path,
        fileName: res?.file_name,
        message: res?.message,
      })
      const total = itemsToDownload.length
      const failed = failedCountOf(res?.message)
      const previews = previewCountOf(res?.message)
      onShowToast?.(
        savedToast(res?.file_path, {
          type: failed > 0 || previews > 0 ? 'warning' : 'success',
          title: failed > 0 ? `Đã tải ${total - failed}/${total} tệp` : asZip ? 'Đã nén ZIP xong' : `Đã tải xong ${total} tệp`,
          name: res?.file_name,
          message:
            failed > 0
              ? `${failed} tệp không tải được — liên kết có thể đã hết hạn, hãy phân tích lại.`
              : previewNote(previews) || undefined,
        })
      )
    } catch (err) {
      reportTaskError(taskId, err, asZip ? 'Nén ZIP thất bại' : 'Tải album thất bại')
    } finally {
      if (typeof unlisten === 'function') unlisten()
    }
  }

  const handleDownloadAlbum = async (asZip = false) => {
    const itemsToDownload = albumImages.filter((img) => selectedImages[img.id])
    if (itemsToDownload.length === 0) {
      onShowToast?.({ type: 'warning', title: 'Hãy chọn ít nhất 1 tệp để tải' })
      return
    }

    let customAlbumName = `${singleMedia?.title || 'Album'}_Media`
    if (asZip) {
      const promptResult = window.prompt(
        'Tên file quá dài có thể gây lỗi nén ZIP. Nhập tên file ZIP bạn muốn (để trống sẽ dùng tên mặc định):',
        customAlbumName
      )
      if (promptResult === null) {
        // Người dùng ấn Cancel
        return
      }
      if (promptResult.trim() !== '') {
        customAlbumName = promptResult.trim()
      }
    }

    await downloadMediaFiles({
      media: singleMedia,
      items: itemsToDownload,
      asZip,
      albumName: customAlbumName,
      sourceKey: 'album',
    })
  }

  // Khoá "đang bận" của nút "Tải về" ở từng mục trong danh sách nhiều link —
  // phải khớp đúng khoá mà nhánh tải tương ứng bên dưới dùng.
  const batchItemSourceKey = (media) => {
    if (media.streams?.length) return streamSourceKey(media, media.streams[0])
    if (media.images?.some((img) => img?.url)) return `post:${media.id || media.originalUrl || ''}`
    return streamSourceKey(media, { quality: 'Tự động' })
  }

  // "Tải về" của một mục trong danh sách nhiều link. Bài chỉ có ảnh (không có
  // stream video) trước đây vẫn bị đưa qua yt-dlp — luôn thất bại với "No video
  // formats found". Nay tải thẳng các tệp ảnh/video của bài vào một thư mục.
  const handleDownloadBatchItem = (media) => {
    if (media.streams?.length) {
      handleDownloadStream(media.streams[0], media)
      return
    }
    const files = (media.images || []).filter((img) => img?.url)
    if (files.length > 0) {
      downloadMediaFiles({
        media,
        items: files,
        asZip: false,
        albumName: `${media.title || 'Album'}_Media`,
        sourceKey: batchItemSourceKey(media),
      })
      return
    }
    handleDownloadStream({ quality: 'Tự động' }, media)
  }

  const handleBatchItemDownload = useStableCallback((media) => handleDownloadBatchItem(media))
  const handleToggleBatchItem = useCallback((index) => {
    setSelectedBatchIds((prev) => ({ ...prev, [index]: !prev[index] }))
  }, [])

  const selectedBatchCount = useMemo(
    () => Object.values(selectedBatchIds).filter(Boolean).length,
    [selectedBatchIds]
  )

  const handleToggleSelectAllBatch = () => {
    if (selectedBatchCount === batchMedias.length) {
      setSelectedBatchIds({})
      return
    }

    const all = {}
    batchMedias.forEach((_, index) => {
      all[index] = true
    })
    setSelectedBatchIds(all)
  }

  const handleDownloadBatchZip = async () => {
    // Chọn theo VỊ TRÍ: hai link khác nhau có thể trả về cùng một media id (vd.
    // youtu.be/x và youtube.com/watch?v=x) — chọn theo id thì tick một ô là tick cả hai.
    const itemsToDownload = batchMedias.filter((_, index) => selectedBatchIds[index])
    if (itemsToDownload.length === 0) {
      onShowToast?.({ type: 'warning', title: 'Hãy chọn ít nhất 1 mục để tải ZIP' })
      return
    }

    const promptResult = window.prompt(
      'Nhập tên file ZIP (để trống sẽ dùng tên mặc định):',
      'Batch_Media'
    )
    if (promptResult === null) return
    const albumName = promptResult.trim() || 'Batch_Media'

    const targetDir = await pickTargetDir('Đã huỷ vì chưa chọn thư mục lưu')
    if (targetDir === null) return

    const taskId = createTaskId()
    startTask(taskId, {
      title: `Nén ZIP: ${itemsToDownload.length} mục`,
      sourceKey: 'batch-zip',
      progress: {
        percent: 0,
        speed: '',
        eta: '',
        status: 'preparing',
        phase: `Chuẩn bị nén ${itemsToDownload.length} mục...`,
      },
    })

    // Một mục lỗi (link hết hạn, video bị chặn...) không được làm hỏng cả gói ZIP:
    // ghi lại rồi tải tiếp, cuối cùng nén những gì đã tải được.
    try {
      const imageItems = itemsToDownload.flatMap((media) =>
        (media.images || [])
          .filter((image) => image.type === 'image' || image.type === 'gif')
          .map((image) => ({
            ...image,
            referer: media.referer || media.originalUrl,
            title: image.title || media.title || 'image',
          }))
      )
      // Mỗi video của bài đăng là một mục tải riêng. Trước đây chỉ lấy video ĐẦU
      // TIÊN (find) nên bài có 3 video chỉ tải về 1. Video đi qua yt-dlp với URL gốc vì
      // stream URL của YouTube là URL ký tạm thời và thường là HLS playlist.
      const videoItems = itemsToDownload.flatMap((media) => {
        const videos = (media.images || []).filter((image) => image.type === 'video')
        if (videos.length > 0) {
          return videos.map((image, i) => ({
            url: image.url,
            title: videos.length > 1 ? `${media.title || 'media'} (video ${i + 1})` : media.title,
            referer: media.referer || media.originalUrl,
            platform: media.platform,
          }))
        }
        if (media.images?.length > 0) return []
        return [{ url: media.originalUrl || media.url, title: media.title, platform: media.platform }]
      })

      const outcome = await downloadIntoAlbum({
        taskId,
        albumName,
        targetDir,
        fileItems: generateBatchMediaFilenames(imageItems, null),
        ytdlpItems: videoItems,
        asZip: true,
        platform: itemsToDownload[0]?.platform,
      })
      if (!outcome) return
      const { res, failures, failedCount, previewCount } = outcome

      const note = previewNote(previewCount)
      const baseSummary = failedCount > 0 ? `Đã nén ZIP · ${failedCount} tệp lỗi` : res?.message
      const summary = note ? `${baseSummary || ''} ${note}`.trim() : baseSummary
      const failureDetail = failedCount > 0 ? formatFailures(failures) : ''
      updateTask(taskId, {
        percent: 100,
        speed: '',
        eta: '',
        status: 'completed',
        phase: 'Hoàn tất',
        filePath: res?.file_path,
        fileName: res?.file_name,
        message: summary,
        detail: failureDetail,
      })
      onShowToast?.({
        ...savedToast(res?.file_path, {
          type: failedCount > 0 || note ? 'warning' : 'success',
          title: failedCount > 0 ? baseSummary : 'Đã nén ZIP xong',
          name: res?.file_name,
          message:
            failedCount > 0
              ? `${describeError(failures[0].err).title}. Bấm "Chi tiết" để xem từng tệp lỗi.`
              : note || undefined,
        }),
        detail: failureDetail,
      })
    } catch (err) {
      reportTaskError(taskId, err, 'Nén ZIP thất bại')
    }
  }

  const resultNote = useMemo(() => mediaNote(singleMedia), [singleMedia])

  const filteredStreams = useMemo(() => {
    if (!singleMedia?.streams) return []
    if (streamFilter === 'all') return singleMedia.streams
    if (streamFilter === 'full') return singleMedia.streams.filter((s) => s.streamType === 'full')
    if (streamFilter === 'mute') return singleMedia.streams.filter((s) => s.streamType === 'mute')
    if (streamFilter === 'audio') return singleMedia.streams.filter((s) => s.streamType === 'audio')
    return singleMedia.streams
  }, [singleMedia, streamFilter])

  const handleClearUrl = () => {
    setUrl('')
    setSingleMedia(null)
    setBatchMedias([])
    setSelectedBatchIds({})
    setAsyncResolved(null)
    setSelectedImages({})
    clearFinishedTasks()
    resetTrimmer()
  }

  const handleClearBatch = () => {
    setBatchText('')
    setLinkStatus({})
    setIsLinkListHidden(false)
    setBatchMedias([])
    setSelectedBatchIds({})
    setSelectedImages({})
    clearFinishedTasks()
  }

  // Bỏ dòng không phải link và dòng trùng; các liên kết còn lại giữ nguyên văn.
  const handleCleanBatch = () => {
    const cleaned = cleanLinkText(batchText)
    const textarea = batchInputRef.current
    if (textarea && !textarea.disabled) {
      // Chọn toàn bộ rồi "gõ" nội dung mới để Ctrl+Z vẫn khôi phục được
      textarea.focus()
      textarea.select()
      if (insertTextAtCursor(cleaned)) return
    }
    setBatchText(cleaned)
  }

  // Khung "Nhiều link" (đã memo) chỉ vẽ lại khi nội dung / trạng thái link đổi
  const handleBatchTextChange = useStableCallback((val) => {
    setBatchText(val)
    setIsLinkListHidden(false)
    if (!val.trim()) {
      setLinkStatus({})
      setBatchMedias([])
      setSelectedImages({})
      clearFinishedTasks()
    }
  })
  const handleLinksPasted = useStableCallback(notifyLinksAdded)
  const handleBatchSubmit = useStableCallback(() => {
    if (!isLoading) handleBatchExtract()
  })

  const handleCopy = async (text) => {
    if (!text) return
    try {
      await navigator.clipboard.writeText(text)
      onShowToast?.({ type: 'success', title: 'Đã sao chép liên kết' })
    } catch {
      // Trước đây luôn báo "Đã sao chép" kể cả khi webview từ chối ghi clipboard
      onShowToast?.({ type: 'warning', title: 'Không sao chép được', message: 'Hãy bôi đen liên kết và nhấn Ctrl+C.' })
    }
  }

  return (
    <div className="downloader-pane">
      {/* Header khu vực Tải theo liên kết */}
      <div className="pane-header">
        <h2 className="pane-title">Tải theo liên kết</h2>
        <div className="pane-toggle-group">
          <button
            type="button"
            className={`pane-toggle-btn ${mode === 'single' ? 'active' : ''}`}
            onClick={() => setMode('single')}
          >
            1 Liên kết
          </button>
          <button
            type="button"
            className={`pane-toggle-btn ${mode === 'batch' ? 'active' : ''}`}
            onClick={() => setMode('batch')}
          >
            Nhiều link ({parsedBatchLinks.length}/{MAX_BATCH_LINKS})
          </button>
        </div>
      </div>

      {/* Form nhập liệu */}
      <div className="pane-input-section">
        {mode === 'single' ? (
          <form onSubmit={handleSingleExtract} className="pane-form">
            <div className="input-group">
              <input
                type="text"
                className="pane-input"
                placeholder="Dán link YouTube, TikTok, Facebook, Instagram... (dán nhiều link sẽ tự chuyển sang Nhiều link)"
                value={url}
                onPaste={handleSingleInputPaste}
                onChange={(e) => {
                  const val = e.target.value
                  setUrl(val)
                  setAsyncResolved(null)
                  if (!val.trim()) {
                    setSingleMedia(null)
                    setBatchMedias([])
                    setSelectedImages({})
                    clearFinishedTasks()
                  }
                }}
                disabled={isLoading}
              />
              {url ? (
                <button
                  type="button"
                  className="input-inline-btn"
                  onClick={handleClearUrl}
                  title="Xóa URL"
                >
                  <IconClose className="w-3.5 h-3.5" />
                </button>
              ) : (
                <button
                  type="button"
                  className="input-inline-btn"
                  onClick={() => handlePaste('single')}
                  title="Dán từ bộ nhớ tạm"
                >
                  <IconPaste className="w-3.5 h-3.5" />
                </button>
              )}
            </div>

            <div className="pane-control-row">
              <div className="pills-group">
                {VIDEO_CONTAINER_OPTIONS.map((f) => (
                  <button
                    key={f.id}
                    type="button"
                    className={`minimal-pill ${videoContainer === f.id ? 'active' : ''}`}
                    title={f.desc}
                    onClick={() => onVideoContainerChange?.(f.id)}
                  >
                    {f.label}
                  </button>
                ))}
              </div>

              {validationState.message && (
                <span className={`validation-hint ${validationState.status === 'matched' ? 'status-ok' : ''}`}>
                  {validationState.message}
                </span>
              )}

              <button
                type="submit"
                className="pane-submit-btn"
                disabled={isLoading || !url.trim()}
              >
                {isLoading ? (
                  <>
                    <span className="minimal-spinner" />
                    <span>{isCancelling ? 'Đang hủy...' : 'Đang bóc tách...'}</span>
                  </>
                ) : (
                  <>
                    <IconDownload className="w-3.5 h-3.5" />
                    <span>Phân tích &amp; Tải</span>
                  </>
                )}
              </button>
              {isLoading && !isCancelling && (
                <button
                  type="button"
                  className="pane-cancel-btn"
                  onClick={handleCancelExtract}
                  title="Hủy giải mã đang chạy"
                >
                  ✕ Hủy
                </button>
              )}
            </div>
          </form>
        ) : (
          <form onSubmit={handleBatchExtract} className="pane-form">
            <div className={`batch-textarea-wrap ${isLinkListHidden ? 'is-list-hidden' : ''}`}>
              {!isLinkListHidden && (
                <LinkListEditor
                  value={batchText}
                  onChange={handleBatchTextChange}
                  analysis={batchAnalysis}
                  statusByKey={linkStatus}
                  maxLinks={MAX_BATCH_LINKS}
                  disabled={isLoading}
                  inputRef={batchInputRef}
                  placeholder={BATCH_PLACEHOLDER}
                  onLinksPasted={handleLinksPasted}
                  onSubmit={handleBatchSubmit}
                />
              )}
              <div className="textarea-footer-bar">
                <span className="textarea-footer-stats">
                  <span className="footer-stat-ok">
                    {parsedBatchLinks.length}/{MAX_BATCH_LINKS} link
                  </span>
                  {batchStatusCounts.ok > 0 && (
                    <span className="footer-stat-done">✓ {batchStatusCounts.ok} xong</span>
                  )}
                  {batchStatusCounts.error > 0 && (
                    <button
                      type="button"
                      className="footer-stat-bad footer-stat-btn"
                      onClick={() => setIsLinkListHidden(false)}
                      title="Xem link nào bị lỗi (rê chuột lên dòng để xem lý do)"
                    >
                      ✕ {batchStatusCounts.error} lỗi
                    </button>
                  )}
                  {batchCounts.duplicate > 0 && <span>{batchCounts.duplicate} trùng</span>}
                  {batchCounts.invalid > 0 && (
                    <span className="footer-stat-bad">{batchCounts.invalid} không hợp lệ</span>
                  )}
                  {batchCounts.overflow > 0 && (
                    <span className="footer-stat-warn">{batchCounts.overflow} vượt giới hạn</span>
                  )}
                </span>
                <div className="textarea-footer-actions">
                  {batchText.trim() && (
                    <button
                      type="button"
                      className="minimal-small-btn"
                      onClick={() => setIsLinkListHidden((hidden) => !hidden)}
                      title={isLinkListHidden ? 'Hiện lại danh sách liên kết' : 'Ẩn danh sách liên kết để xem kết quả rộng hơn'}
                    >
                      {isLinkListHidden ? 'Hiện link' : 'Thu gọn'}
                    </button>
                  )}
                  {batchCounts.duplicate + batchCounts.invalid > 0 && !isLoading && (
                    <button
                      type="button"
                      className="minimal-small-btn"
                      onClick={handleCleanBatch}
                      title="Bỏ các dòng trùng và dòng không phải liên kết (Ctrl+Z để hoàn tác)"
                    >
                      Dọn dẹp
                    </button>
                  )}
                  <button
                    type="button"
                    className="minimal-small-btn"
                    onClick={() => handlePaste('batch')}
                    disabled={isLoading}
                  >
                    Dán thêm
                  </button>
                  {batchText && (
                    <button
                      type="button"
                      className="minimal-small-btn"
                      onClick={handleClearBatch}
                      disabled={isLoading}
                    >
                      Xóa
                    </button>
                  )}
                </div>
              </div>
            </div>

            {/* Container + tùy chọn + nút phân tích trên CÙNG một hàng (tự xuống dòng khi
                hẹp) — tiết kiệm chiều cao cho phần kết quả bên dưới */}
            <div className="pane-control-row is-wrapping">
              <div className="pills-group">
                {VIDEO_CONTAINER_OPTIONS.map((f) => (
                  <button
                    key={f.id}
                    type="button"
                    className={`minimal-pill ${videoContainer === f.id ? 'active' : ''}`}
                    title={f.desc}
                    onClick={() => onVideoContainerChange?.(f.id)}
                  >
                    {f.label}
                  </button>
                ))}
              </div>
              <button
                type="button"
                className={`minimal-small-btn ${isOptionsOpen ? 'active' : ''}`}
                onClick={() => setIsOptionsOpen(!isOptionsOpen)}
                title="Tùy chọn tải nâng cao"
              >
                <IconSettings className="w-3 h-3" />
                <span>Tùy chọn</span>
              </button>

              {/* Nút chính + Hủy luôn đi cùng nhau, nằm bên phải kể cả khi hàng xuống dòng */}
              <div className="control-row-actions">
                <button
                  type="submit"
                  className="pane-submit-btn"
                  disabled={isLoading || parsedBatchLinks.length === 0}
                  title="Phân tích tất cả liên kết (Ctrl+Enter)"
                >
                  {isLoading ? (
                    <>
                      <span className="minimal-spinner" />
                      <span>
                        {isCancelling
                          ? 'Đang hủy...'
                          : `Đang phân tích ${batchProgress.current}/${batchProgress.total}...`}
                      </span>
                    </>
                  ) : (
                    <>
                      <IconDownload className="w-3.5 h-3.5" />
                      <span>Bóc tách hàng loạt</span>
                    </>
                  )}
                </button>
                {isLoading && !isCancelling && (
                  <button
                    type="button"
                    className="pane-cancel-btn"
                    onClick={handleCancelExtract}
                    title="Hủy giải mã đang chạy"
                  >
                    ✕ Hủy
                  </button>
                )}
              </div>
            </div>

            {/* Options box cho batch mode */}
            {isOptionsOpen && (
              <div className="download-options-inline-box">
                <label className="checkbox-opt-label" title="Tải 8 mảnh HLS/DASH song song thay vì 4 — nhanh hơn trên mạng mạnh, tốn thêm chút RAM">
                  <input
                    type="checkbox"
                    checked={accelerate}
                    onChange={(e) => onAccelerateChange?.(e.target.checked)}
                  />
                  <span>Tăng tốc đa luồng</span>
                </label>
                <label className="checkbox-opt-label" title="Ghi tiêu đề, tác giả, ngày đăng và chương vào tệp video (tệp âm thanh luôn được ghi)">
                  <input
                    type="checkbox"
                    checked={embedMetadata}
                    onChange={(e) => onEmbedMetadataChange?.(e.target.checked)}
                  />
                  <span>Nhúng Metadata</span>
                </label>
                <label
                  className={`checkbox-opt-label ${batchLimits.embedThumbnail ? 'is-disabled' : ''}`}
                  title={batchLimits.embedThumbnail || 'Gắn ảnh bìa vào tệp video MP4 / MKV (tệp âm thanh luôn có ảnh bìa)'}
                >
                  <input
                    type="checkbox"
                    checked={embedThumbnail && !batchLimits.embedThumbnail}
                    disabled={Boolean(batchLimits.embedThumbnail)}
                    onChange={(e) => onEmbedThumbnailChange?.(e.target.checked)}
                  />
                  <span>Nhúng Thumbnail</span>
                </label>
                <label className="checkbox-opt-label" title="Tải bằng aria2c (8 kết nối) — cần cài aria2c">
                  <input
                    type="checkbox"
                    checked={useAria2c}
                    onChange={(e) => onUseAria2cChange?.(e.target.checked)}
                  />
                  <span>Tải bằng aria2c</span>
                </label>
                {containerNote(videoContainer) && (
                  <p className="tools-setting-hint options-note">{containerNote(videoContainer)}</p>
                )}
              </div>
            )}

          </form>
        )}
      </div>

      {/* Khu vực hiển thị kết quả (Scrollable) */}
      <div className="pane-results-container">
        {/* Tiến trình của mọi lượt tải trong khung này — nằm ngoài khối kết quả để
            đóng kết quả không làm mất nút Huỷ của lượt tải đang chạy */}
        <DownloadTaskList
          tasks={downloadTasks}
          onCancel={handleCancelDownload}
          onDismiss={dismissTask}
          onShowToast={onShowToast}
        />

        {/* Kết quả tải đơn */}
        {singleMedia && (
          <div className="result-content-wrap">
            {/* Header thông tin media */}
            <div className="media-summary-row">
              <div className="media-thumb-box">
                {safeThumbSrc(singleMedia.thumbnail, singleMedia.highResThumbnail) ? (
                  <img
                    src={safeThumbSrc(singleMedia.thumbnail, singleMedia.highResThumbnail)}
                    alt={singleMedia.title}
                    className="preview-img"
                    referrerPolicy="no-referrer"
                    onError={(e) => {
                      e.currentTarget.style.display = 'none'
                    }}
                  />
                ) : (
                  <div className="preview-img thumb-placeholder">
                    <IconVideo className="w-5 h-5" />
                  </div>
                )}
                {singleMedia.duration && (
                  <span className="duration-tag">{singleMedia.duration}</span>
                )}
              </div>

              <div className="media-info-box">
                <div className="media-title-line">
                  <h3 className="media-title" title={singleMedia.title}>
                    {singleMedia.title || 'Phương tiện đã bóc tách'}
                  </h3>
                  <button
                    type="button"
                    className="icon-close-small"
                    onClick={() => setSingleMedia(null)}
                    title="Đóng kết quả"
                  >
                    <IconClose className="w-3.5 h-3.5" />
                  </button>
                </div>

                <p className="media-meta-line">
                  {singleMedia.platform?.toUpperCase()}
                  {singleMedia.author && ` • @${singleMedia.author}`}
                  {singleMedia.views && ` • ${singleMedia.views}`}
                </p>

                {/* Các nút công cụ nhanh */}
                <div className="media-actions-toolbar">
                  <button
                    type="button"
                    className="minimal-small-btn"
                    onClick={() => handleCopy(singleMedia.originalUrl)}
                    disabled={!singleMedia.originalUrl}
                    title={singleMedia.originalUrl ? 'Sao chép liên kết gốc' : 'Kết quả này không có liên kết gốc'}
                  >
                    <IconCopy className="w-3 h-3" />
                    <span>Copy URL</span>
                  </button>
                  <button
                    type="button"
                    className="minimal-small-btn"
                    onClick={handleDownloadThumbnail}
                  >
                    <span>Lưu Thumbnail</span>
                  </button>
                  {/* Chỉ cắt được luồng video / âm thanh: bài chỉ có ảnh không có gì để cắt */}
                  {singleMedia.streams?.length > 0 && (
                    <button
                      type="button"
                      className={`minimal-small-btn ${isTrimmerOpen ? 'active' : ''}`}
                      onClick={() => setIsTrimmerOpen(!isTrimmerOpen)}
                      title="Chỉ tải một đoạn của video / âm thanh"
                    >
                      <IconScissors className="w-3 h-3" />
                      <span>Cắt đoạn</span>
                    </button>
                  )}
                  <button
                    type="button"
                    className={`minimal-small-btn ${isOptionsOpen ? 'active' : ''}`}
                    onClick={() => setIsOptionsOpen(!isOptionsOpen)}
                  >
                    <IconSettings className="w-3 h-3" />
                    <span>Tùy chọn tải</span>
                  </button>
                </div>
              </div>
            </div>

            {/* Trimmer box (nếu mở) */}
            {isTrimmerOpen && (
              <div className="trimmer-inline-box">
                <span className="trimmer-label">Cắt clip:</span>
                <input
                  type="text"
                  className="trimmer-input"
                  placeholder="00:00"
                  value={trimStart}
                  onChange={(e) => setTrimStart(e.target.value)}
                  title="Thời điểm bắt đầu (vd: 90, 1:30 hoặc 01:02:03) — để trống là từ đầu"
                  aria-label="Thời điểm bắt đầu"
                  aria-invalid={!trimCheck.ok && /bắt đầu/.test(trimCheck.error) ? 'true' : undefined}
                />
                <span>đến</span>
                <input
                  type="text"
                  className="trimmer-input"
                  placeholder="00:30"
                  value={trimEnd}
                  onChange={(e) => setTrimEnd(e.target.value)}
                  title="Thời điểm kết thúc (vd: 1:00) — để trống là tới hết video"
                  aria-label="Thời điểm kết thúc"
                  aria-invalid={!trimCheck.ok && /kết thúc/.test(trimCheck.error) ? 'true' : undefined}
                />
                <div className="trimmer-presets">
                  <button
                    type="button"
                    className="btn-trim-preset"
                    onClick={() => { setTrimStart('00:00'); setTrimEnd('00:30') }}
                  >
                    30s đầu
                  </button>
                  <button
                    type="button"
                    className="btn-trim-preset"
                    onClick={() => { setTrimStart('00:00'); setTrimEnd('01:00') }}
                  >
                    1p đầu
                  </button>
                  {(trimStart || trimEnd) && (
                    <button
                      type="button"
                      className="btn-trim-preset btn-trim-reset"
                      onClick={() => { setTrimStart(''); setTrimEnd('') }}
                    >
                      Đặt lại
                    </button>
                  )}
                </div>
                <span
                  className={`trimmer-status ${trimCheck.ok ? '' : 'is-error'}`}
                  role={trimCheck.ok ? undefined : 'alert'}
                >
                  {trimCheck.ok
                    ? trimCheck.summary || 'Để trống cả hai mốc là tải nguyên video.'
                    : trimCheck.error}
                </span>
              </div>
            )}

            {/* Advanced download options box (nếu mở) — Tải đơn link */}
            {isOptionsOpen && (
              <div className="download-options-inline-box">
                <label className="checkbox-opt-label" title="Tải 8 mảnh HLS/DASH song song thay vì 4 — nhanh hơn trên mạng mạnh, tốn thêm chút RAM">
                  <input
                    type="checkbox"
                    checked={accelerate}
                    onChange={(e) => onAccelerateChange?.(e.target.checked)}
                  />
                  <span>Tăng tốc đa luồng</span>
                </label>

                <label
                  className="checkbox-opt-label"
                  title={`Ghi tiêu đề, tác giả, ngày đăng${isTrimming ? '' : ' và chương'} vào tệp video (tệp âm thanh luôn được ghi)`}
                >
                  <input
                    type="checkbox"
                    checked={embedMetadata}
                    onChange={(e) => onEmbedMetadataChange?.(e.target.checked)}
                  />
                  <span>Nhúng Metadata</span>
                </label>

                <label
                  className={`checkbox-opt-label ${limits.embedThumbnail ? 'is-disabled' : ''}`}
                  title={limits.embedThumbnail || 'Gắn ảnh bìa vào tệp video MP4 / MKV (tệp âm thanh luôn có ảnh bìa)'}
                >
                  <input
                    type="checkbox"
                    checked={embedThumbnail && !limits.embedThumbnail}
                    disabled={Boolean(limits.embedThumbnail)}
                    onChange={(e) => onEmbedThumbnailChange?.(e.target.checked)}
                  />
                  <span>Nhúng Thumbnail</span>
                </label>

                <label
                  className={`checkbox-opt-label ${limits.embedSubs ? 'is-disabled' : ''}`}
                  title={limits.embedSubs || `Nhúng phụ đề ${subLangsLabel} vào tệp video (gồm cả phụ đề tự động). Nhiều ngôn ngữ thì chọn ở ô "Phụ đề" bên dưới.`}
                >
                  <input
                    type="checkbox"
                    checked={embedSubs && !limits.embedSubs}
                    disabled={Boolean(limits.embedSubs)}
                    onChange={(e) => setEmbedSubs(e.target.checked)}
                  />
                  <span>Nhúng Phụ đề{!limits.embedSubs && subLangsLabel ? ` (${shortenMiddle(subLangsLabel, 28)})` : ''}</span>
                </label>

                <label
                  className={`checkbox-opt-label ${limits.sponsorBlock ? 'is-disabled' : ''}`}
                  title={limits.sponsorBlock || 'Tự động cắt bỏ đoạn quảng cáo tài trợ, intro... (dữ liệu từ SponsorBlock)'}
                >
                  <input
                    type="checkbox"
                    checked={sponsorBlock && !limits.sponsorBlock}
                    disabled={Boolean(limits.sponsorBlock)}
                    onChange={(e) => setSponsorBlock(e.target.checked)}
                  />
                  <span>Bỏ đoạn tài trợ (YouTube)</span>
                </label>

                <label
                  className={`checkbox-opt-label ${limits.splitChapters ? 'is-disabled' : ''}`}
                  title={limits.splitChapters || 'Tách video thành nhiều tệp theo từng chương (vẫn giữ tệp đầy đủ)'}
                >
                  <input
                    type="checkbox"
                    checked={splitChapters && !limits.splitChapters}
                    disabled={Boolean(limits.splitChapters)}
                    onChange={(e) => setSplitChapters(e.target.checked)}
                  />
                  <span>Tách theo chương{chapterCount > 0 ? ` (${chapterCount} chương)` : ''}</span>
                </label>

                <label className="checkbox-opt-label" title="Tải bằng aria2c (8 kết nối) — cần cài aria2c; nếu chưa cài sẽ tự dùng bộ tải mặc định">
                  <input
                    type="checkbox"
                    checked={useAria2c}
                    onChange={(e) => onUseAria2cChange?.(e.target.checked)}
                  />
                  <span>Tải bằng aria2c</span>
                </label>

                <div className="format-container-picker">
                  <span className="picker-label">Định dạng file:</span>
                  <select
                    className="minimal-select"
                    value={videoContainer}
                    onChange={(e) => onVideoContainerChange?.(e.target.value)}
                    aria-label="Định dạng container video đầu ra"
                  >
                    {VIDEO_CONTAINER_OPTIONS.map((f) => (
                      <option key={f.id} value={f.id}>
                        {f.label} — {f.desc}
                      </option>
                    ))}
                  </select>
                  <span className="tools-setting-hint">
                    {containerNote(videoContainer) || 'Chỉ áp dụng khi tải video; stream âm thanh vẫn là audio.'}
                  </span>
                </div>

                {isTrimming && (
                  <p className="tools-setting-hint options-note">
                    ✂️ Đang cắt đoạn: không nhúng phụ đề / chương, không tách chương và không bỏ đoạn tài trợ — các mốc
                    đó tính theo video gốc nên sẽ lệch với đoạn cắt.
                  </p>
                )}
              </div>
            )}

            {/* Phụ đề có sẵn (Nếu nhiều hơn 2 thì dùng Dropdown chọn gọn gàng) */}
            {singleMedia.subtitles && singleMedia.subtitles.length > 0 && (
              <div className="subtitles-section">
                <div className="sub-title-label">
                  <IconSubtitle className="w-3.5 h-3.5 text-blue-400" />
                  <span>Phụ đề ({singleMedia.subtitles.length}):</span>
                </div>
                {singleMedia.subtitles.length <= 2 ? (
                  <div className="sub-pills-row">
                    {singleMedia.subtitles.map((sub) => (
                      <button
                        key={sub.lang}
                        type="button"
                        className="minimal-pill-small"
                        onClick={() => handleDownloadSubtitle(sub)}
                      >
                        <IconSubtitle className="w-3 h-3" />
                        <span>{sub.name || sub.lang}</span>
                      </button>
                    ))}
                  </div>
                ) : (
                  <div className="sub-dropdown-control">
                    <select
                      className="sub-select-dropdown"
                      value={selectedSubLang}
                      onChange={(e) => setUserSelectedSubLang(e.target.value)}
                    >
                      {singleMedia.subtitles.map((sub) => (
                        <option key={sub.lang} value={sub.lang}>
                          {sub.name ? `${sub.name} (${sub.lang})` : sub.lang}
                        </option>
                      ))}
                    </select>
                    <button
                      type="button"
                      className="btn-download-sub-action"
                      onClick={() => {
                        const chosen =
                          singleMedia.subtitles.find((s) => s.lang === selectedSubLang) ||
                          singleMedia.subtitles[0]
                        if (chosen) handleDownloadSubtitle(chosen)
                      }}
                    >
                      <IconDownload className="w-3.5 h-3.5" />
                      <span>Tải phụ đề</span>
                    </button>
                  </div>
                )}
              </div>
            )}

            {/* Nếu là bài viết Album Ảnh */}
            {albumImages.length > 0 && (
              <div className="album-section">
                <div className="album-header-bar">
                  <span className="album-count-text">
                    Album {albumVideoOrder.total > 0 ? 'media' : 'ảnh'} ({albumImages.length} tệp)
                  </span>
                  <div className="album-actions-group">
                    <button
                      type="button"
                      className="minimal-small-btn"
                      onClick={handleToggleSelectAllImages}
                    >
                      {selectedImageCount === albumImages.length ? 'Bỏ chọn' : 'Chọn tất cả'}
                    </button>
                    {selectedImageCount > 0 && (
                      <>
                        <button
                          type="button"
                          className="minimal-small-btn btn-success"
                          onClick={() => handleDownloadAlbum(false)}
                          disabled={isAlbumBusy}
                          title="Tải ảnh trực tiếp vào một thư mục riêng biệt"
                        >
                          <span>📁 Tải thư mục ({selectedImageCount})</span>
                        </button>
                        <button
                          type="button"
                          className="minimal-small-btn btn-success"
                          onClick={() => handleDownloadAlbum(true)}
                          disabled={isAlbumBusy}
                          title="Đóng gói toàn bộ ảnh đã chọn thành file nén ZIP"
                        >
                          <IconZip className="w-3 h-3" />
                          <span>Tải ZIP ({selectedImageCount})</span>
                        </button>
                      </>
                    )}
                  </div>
                </div>

                <AlbumGrid
                  key={singleMedia.id || singleMedia.originalUrl}
                  images={albumImages}
                  selected={selectedImages}
                  videoOrder={albumVideoOrder}
                  onToggle={handleToggleImage}
                  onDownload={handleImageDownload}
                />
              </div>
            )}

            {/* Cảnh báo khi không có gì tải được (DRM, chỉ là một mảnh luồng...) — hiện đúng
                lý do engine gửi về thay vì luôn nói về DRM. */}
            {singleMedia.streams !== null && singleMedia.streams !== undefined &&
             singleMedia.streams.length === 0 && resultNote?.kind === 'warning' && (
              <div className="stream-not-found-notice">
                <div className="stream-not-found-icon">🔒</div>
                <div className="stream-not-found-text">
                  <strong>Không tìm được nguồn video tải được</strong>
                  <p>{resultNote.text}</p>
                  {/DRM/.test(resultNote.text) && (
                    <p className="stream-not-found-hint">💡 Thử mở trang bằng trình duyệt, chọn chất lượng rồi sao chép link luồng (.m3u8) dán vào đây.</p>
                  )}
                </div>
              </div>
            )}

            {/* Lưu ý cho kết quả vẫn tải được (link chỉ có hình / chỉ có tiếng / chỉ là mảnh luồng) */}
            {resultNote?.kind === 'info' && (
              <div className="stream-info-note" role="note">
                <span aria-hidden="true">ℹ️</span>
                <span>{resultNote.text}</span>
              </div>
            )}

            {/* Badge khi stream được phát hiện bởi Playwright sniffer */}
            {singleMedia.description?.startsWith('🔍') && singleMedia.streams && singleMedia.streams.length > 0 && (
              <div className="sniff-success-badge">
                🔍 Đã phát hiện {singleMedia.streams.length} nguồn stream ẩn qua Network Interceptor
              </div>
            )}

            {/* Danh sách định dạng Video / Âm thanh. Hiện theo danh sách GỐC chứ không
                theo danh sách đã lọc: trước đây chọn tab không có định dạng nào (vd.
                "Chỉ video" với video Facebook) làm biến mất luôn thanh tab, không quay lại được. */}
            {singleMedia.streams?.length > 0 && (
              <div className="streams-section">
                {/* Bộ lọc format stream */}
                <div className="streams-filter-bar">
                  <button
                    type="button"
                    className={`stream-tab-btn ${streamFilter === 'all' ? 'active' : ''}`}
                    onClick={() => setStreamFilter('all')}
                  >
                    Tất cả định dạng
                  </button>
                  <button
                    type="button"
                    className={`stream-tab-btn ${streamFilter === 'full' ? 'active' : ''}`}
                    onClick={() => setStreamFilter('full')}
                  >
                    Có tiếng
                  </button>
                  <button
                    type="button"
                    className={`stream-tab-btn ${streamFilter === 'mute' ? 'active' : ''}`}
                    onClick={() => setStreamFilter('mute')}
                  >
                    Chỉ video
                  </button>
                  <button
                    type="button"
                    className={`stream-tab-btn ${streamFilter === 'audio' ? 'active' : ''}`}
                    onClick={() => setStreamFilter('audio')}
                  >
                    Âm thanh
                  </button>
                </div>

                {/* Danh sách các stream */}
                <div className="streams-list">
                  {filteredStreams.length === 0 && (
                    <p className="empty-subtle-hint">Không có định dạng nào thuộc nhóm này.</p>
                  )}
                  {filteredStreams.map((stream, sIdx) => (
                    <StreamRow
                      key={stream.formatId || stream.quality || sIdx}
                      stream={stream}
                      isBusy={busyKeys.has(streamSourceKey(singleMedia, stream))}
                      onDownload={handleStreamDownload}
                    />
                  ))}
                </div>
              </div>
            )}
          </div>
        )}

        {/* Kết quả nhiều link (Batch) */}
        {batchMedias && batchMedias.length > 0 && (
          <div className="batch-results-list">
            <div className="batch-results-header">
              <span>Đã bóc tách {batchMedias.length} liên kết</span>
              <div className="profile-top-actions">
                <button
                  type="button"
                  className="minimal-small-btn"
                  onClick={handleToggleSelectAllBatch}
                >
                  {selectedBatchCount === batchMedias.length ? 'Bỏ chọn' : 'Chọn tất cả'}
                </button>
                {selectedBatchCount > 0 && (
                  <button
                    type="button"
                    className="minimal-small-btn btn-success"
                    onClick={handleDownloadBatchZip}
                    disabled={isBatchZipBusy}
                    title="Đóng gói các mục đã chọn thành file ZIP"
                  >
                    <IconZip className="w-3 h-3" />
                    <span>Tải ZIP ({selectedBatchCount})</span>
                  </button>
                )}
                <button
                  type="button"
                  className="minimal-small-btn"
                  onClick={() => {
                    setBatchMedias([])
                    setSelectedBatchIds({})
                  }}
                >
                  Xóa kết quả
                </button>
              </div>
            </div>

            <div className="batch-items-stack">
              {batchMedias.map((m, idx) => (
                <BatchResultRow
                  key={idx}
                  media={m}
                  index={idx}
                  isSelected={Boolean(selectedBatchIds[idx])}
                  isBusy={busyKeys.has(batchItemSourceKey(m))}
                  onToggle={handleToggleBatchItem}
                  onDownload={handleBatchItemDownload}
                />
              ))}
            </div>
          </div>
        )}

        {/* Trạng thái trống tối giản */}
        {!singleMedia && (!batchMedias || batchMedias.length === 0) && (
          <div className="pane-empty-state">
            <p className="empty-subtle-hint">
              Dán liên kết video, Reels hoặc album bài viết để phân tích và tải về
            </p>
          </div>
        )}
      </div>
    </div>
  )
}

// Khung chỉ vẽ lại khi props đổi (xem chú thích cuối AccountDownloader)
export default memo(LinkDownloader)
