import { memo, useCallback, useEffect, useState, useMemo, useRef } from 'react'
import {
  IconClose,
  IconPaste,
  IconVideo,
  IconImage,
  IconDownload,
  IconZip,
  IconSettings,
} from './Icons'
import { detectPlatform, VIDEO_CONTAINER_OPTIONS, previewSrcOf } from '../constants'
import {
  crawlProfile,
  cancelExtraction,
  cancelDownload,
  startNativeDownload,
  createTaskId,
  downloadDirectFile,
  downloadAlbumBatch,
  onDownloadProgress,
  askForDownloadDirectory,
  getAlwaysAskDownloadDir,
} from '../services/api'
import { DownloadTaskList } from './DownloadProgressCard'
import { useDownloadTasks, parseSpeed, formatSpeed } from '../hooks/useDownloadTasks'
import { useStableCallback } from '../hooks/useStableCallback'
import { describeError, errorText, previewCountOf, previewNote } from '../utils/messages'
import { concurrentFragmentsFor } from '../utils/media'
import { containerNote, optionLimits } from '../utils/downloadOptions'
import { errorToast, openFolderAction, savedToast } from '../utils/toasts'

// Số tệp lỗi trong câu tổng kết của backend: "Đã tải 3 tệp ..., 2 tệp thất bại."
const failedCountOf = (message) => Number(/(\d+) tệp thất bại/.exec(message || '')?.[1] || 0)

// Danh sách lỗi từng tệp, đặt sau nút "Chi tiết" thay vì nhồi vào câu thông báo
const formatFailures = (failures) =>
  failures
    .map(({ label, err }) => {
      const info = describeError(err)
      return `• ${label}: ${info.title}${info.detail ? `\n  ${info.detail}` : ''}`
    })
    .join('\n')

function safeMediaTitle(item, fallback = 'media') {
  // Một bài đăng có thể chứa nhiều ảnh. Ghép mã bài đăng + số thứ tự trong bài
  // để các ảnh cùng một bài không đè lên nhau và vẫn nhìn ra được chúng đi cùng
  // nhau khi mở thư mục tải về.
  const parts = [item?.title || fallback]
  if (item?.postId) {
    parts.push(item.postId)
  }
  if (item?.totalInPost > 1 && item?.indexInPost) {
    parts.push(`${String(item.indexInPost).padStart(2, '0')}of${item.totalInPost}`)
  }
  parts.push(item?.id ?? '')

  const cleaned = parts
    .filter((part) => part !== '' && part != null)
    .join('_')
    .replace(/[/\0\\:*?"<>|;&$!`\n\r\t]/g, '_')
    .replace(/\.{2,}/g, '_')
    .trim()
    .replace(/^\.+|\.+$/g, '')
  return Array.from(cleaned || fallback).slice(0, 80).join('') || fallback
}

/**
 * Một ô trong lưới kết quả quét tài khoản.
 *
 * Lưới có thể có hàng nghìn ô ("Tất cả"). Trước đây mỗi sự kiện tiến trình tải (vài
 * lần mỗi giây cho mỗi video, mỗi tệp của album) vẽ lại TOÀN BỘ lưới: tải nhiều tệp
 * là giao diện giật, CPU tăng vọt, có lúc đứng hẳn. Nay ô chỉ vẽ lại khi chính nó
 * đổi (chọn / bỏ chọn / bắt đầu hoặc xong tải).
 */
const ProfileGridItem = memo(function ProfileGridItem({ item, isSelected, isDownloading, onToggle, onDownload }) {
  const thumbSrc = previewSrcOf(item)
  return (
    <div
      className={`profile-grid-item ${isSelected ? 'is-selected' : ''}`}
      onClick={() => onToggle(item.id)}
    >
      <div className="profile-item-thumb-box">
        {thumbSrc ? (
          <img
            src={thumbSrc}
            alt=""
            className="profile-item-thumb"
            loading="lazy"
            decoding="async"
            onError={(e) => {
              e.target.style.display = 'none'
            }}
          />
        ) : (
          <div className="profile-item-thumb thumb-placeholder">
            <IconVideo className="w-5 h-5" />
          </div>
        )}
        {item.duration && (
          <span className="duration-tag">{item.duration}</span>
        )}
        <input
          type="checkbox"
          className="profile-item-checkbox"
          checked={isSelected}
          onChange={(e) => {
            e.stopPropagation()
            onToggle(item.id)
          }}
          onClick={(e) => e.stopPropagation()}
        />
      </div>

      <div className="profile-item-details">
        <span className="profile-item-title" title={item.title}>
          {item.title || 'Phương tiện'}
        </span>
        <div className="profile-item-footer">
          <span className="item-quality-pill">
            {item.totalInPost > 1
              ? `${item.type === 'video' ? 'Video' : 'Ảnh'} ${item.indexInPost}/${item.totalInPost}${item.quality ? ` • ${item.quality}` : ''}`
              : item.quality || 'HD'}
          </span>
          <button
            type="button"
            className="profile-download-btn"
            onClick={(e) => {
              e.stopPropagation()
              onDownload(item)
            }}
            disabled={isDownloading}
            title={item.type === 'video' ? 'Tải video này' : 'Tải ảnh này'}
          >
            {isDownloading ? (
              <span className="minimal-spinner" />
            ) : (
              <IconDownload className="w-3 h-3" />
            )}
          </button>
        </div>
      </div>
    </div>
  )
})

// Số ô vẽ thêm mỗi lần (bội số của 2 cột)
const GRID_PAGE_SIZE = 240

/**
 * Toàn bộ lưới kết quả.
 *
 * - `memo` ở cấp LƯỚI: sự kiện tiến trình chỉ đổi danh sách tác vụ chứ không đổi props
 *   của lưới, nên React bỏ qua cả lưới thay vì so sánh lại từng ô.
 * - Vẽ dần từng trang, tự nạp thêm khi cuộn gần cuối: quét "Tất cả" có thể ra hàng
 *   chục nghìn tệp; mỗi ô có ảnh lazy-load mà trình duyệt phải theo dõi ở MỌI khung
 *   hình, nên 10.000 ô trong DOM tốn ~70 ms mỗi khung khi đang tải — giao diện đứng.
 *   "Chọn tất cả" / tải vẫn áp dụng cho toàn bộ danh sách, kể cả phần chưa vẽ.
 * - `busyItemKey`: các khoá "item:<id>" đang tải, nối bằng xuống dòng — là chuỗi nên
 *   chỉ khác đi khi có ô bắt đầu / kết thúc tải.
 *
 * Mỗi kết quả quét mới phải gắn `key` mới để lưới bắt đầu lại từ trang đầu.
 */
const ProfileGrid = memo(function ProfileGrid({ items, selectedIds, busyItemKey, onToggle, onDownload }) {
  const busy = useMemo(() => new Set(busyItemKey ? busyItemKey.split('\n') : []), [busyItemKey])
  const [limit, setLimit] = useState(GRID_PAGE_SIZE)
  const sentinelRef = useRef(null)
  const shown = items.length > limit ? items.slice(0, limit) : items
  const remaining = items.length - shown.length

  const showMore = useCallback(() => setLimit((current) => current + GRID_PAGE_SIZE), [])

  // Tự vẽ thêm khi mốc cuối lưới tới gần vùng nhìn thấy. Tạo lại observer sau mỗi
  // trang: nếu mốc VẪN trong vùng (màn hình cao) thì lần quan sát đầu nạp tiếp luôn.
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
      <div className="profile-grid">
        {shown.map((item) => (
          <ProfileGridItem
            key={item.id}
            item={item}
            isSelected={Boolean(selectedIds[item.id])}
            isDownloading={busy.has(`item:${item.id}`)}
            onToggle={onToggle}
            onDownload={onDownload}
          />
        ))}
      </div>
      {remaining > 0 && (
        <div className="profile-grid-more" ref={sentinelRef}>
          <button type="button" className="minimal-small-btn" onClick={showMore}>
            Hiện thêm {Math.min(GRID_PAGE_SIZE, remaining)} tệp (còn {remaining})
          </button>
        </div>
      )}
    </>
  )
})

function AccountDownloader({ onShowToast, dlOptions = {} }) {
  // Shared download options từ App level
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

  // Số mảnh HLS/DASH tải song song (xem concurrentFragmentsFor)
  const concurrentFragments = concurrentFragmentsFor(accelerate)
  // MOV / WebM / GIF không chứa được ảnh bìa (xem optionLimits)
  const thumbnailLimit = optionLimits(null, { videoContainer }).embedThumbnail
  // maxParallelVideos: số video tải song song trong batch
  const maxParallelVideos = accelerate ? 2 : 1

  const [accountInput, setAccountInput] = useState('')
  const [selectedPlatform, setSelectedPlatform] = useState('auto')
  const [mediaTypeFilter, setMediaTypeFilter] = useState('all') // 'all' | 'video' | 'image'
  const [crawlLimit, setCrawlLimit] = useState('20')
  const [rangeFrom, setRangeFrom] = useState('1')
  const [rangeTo, setRangeTo] = useState('20')
  const [isCrawling, setIsCrawling] = useState(false)
  const [statusText, setStatusText] = useState('')
  const [elapsedCrawl, setElapsedCrawl] = useState(0)
  const [isOptionsOpen, setIsOptionsOpen] = useState(false)

  // Kết quả quét tài khoản
  const [profileResult, setProfileResult] = useState(null)
  // Tăng mỗi lần có kết quả quét mới → lưới (vẽ dần) bắt đầu lại từ trang đầu
  const [resultSeq, setResultSeq] = useState(0)
  const [selectedBatchIds, setSelectedBatchIds] = useState({})
  const [isCancellingCrawl, setIsCancellingCrawl] = useState(false)
  const crawlTaskRef = useRef(null)
  // Bấm Huỷ thì lượt quét kết thúc bằng lỗi "Đã huỷ...": không được báo như lỗi thật
  const crawlCancelledRef = useRef(false)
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

  // Tự động nhận diện platform từ input hoặc dùng platform đã chọn
  const detected = detectPlatform(accountInput)
  const activePlatform = selectedPlatform !== 'auto' ? selectedPlatform : (detected || undefined)

  const profileMediaList = useMemo(() => profileResult?.media || [], [profileResult])
  const selectedProfileCount = useMemo(
    () => Object.values(selectedBatchIds).filter(Boolean).length,
    [selectedBatchIds]
  )

  const handleClearAccount = () => {
    setAccountInput('')
    setProfileResult(null)
    setSelectedBatchIds({})
    clearFinishedTasks()
    setStatusText('')
  }

  const handlePaste = async () => {
    try {
      const text = await navigator.clipboard.readText()
      if (text?.trim()) {
        setAccountInput(text.trim())
      } else {
        onShowToast?.({ type: 'info', title: 'Bộ nhớ tạm đang trống' })
      }
    } catch {
      onShowToast?.({ type: 'info', title: 'Hãy dùng Ctrl+V để dán', message: 'Ứng dụng chưa được phép đọc bộ nhớ tạm.' })
    }
  }

  const handleStartCrawl = async (e) => {
    e?.preventDefault()
    const target = accountInput.trim()
    if (!target) {
      onShowToast?.({ type: 'warning', title: 'Vui lòng nhập @username hoặc liên kết tài khoản' })
      return
    }

    if ((target.startsWith('@') || (!target.includes('.') && !target.includes('/'))) && (!activePlatform || activePlatform === 'auto')) {
      onShowToast?.({
        type: 'warning',
        title: 'Hãy chọn nền tảng cho username',
        message: 'Bấm chọn Facebook, Instagram, X... ở hàng "Nền tảng" bên dưới rồi quét lại.',
      })
      return
    }

    setIsCrawling(true)
    setIsCancellingCrawl(false)
    crawlCancelledRef.current = false
    setElapsedCrawl(0)
    setStatusText('Đang kết nối tài khoản...')
    const crawlTaskId = createTaskId()
    crawlTaskRef.current = crawlTaskId

    // Không có cách nào biết trước tổng số bài viết, nên hiển thị thời gian đã
    // trôi qua (số liệu thật) thay vì một thanh phần trăm tự bịa.
    const startedAt = Date.now()
    const elapsedTimer = setInterval(() => {
      setElapsedCrawl(Math.floor((Date.now() - startedAt) / 1000))
    }, 1000)

    try {
      const isRange = crawlLimit === 'range'
      let startNum = undefined
      let endNum = undefined
      let limitNum = 20

      if (isRange) {
        startNum = Math.max(1, parseInt(rangeFrom, 10) || 1)
        endNum = Math.max(startNum, parseInt(rangeTo, 10) || startNum)
        limitNum = Math.max(1, endNum - startNum + 1)
      } else if (crawlLimit === 'all') {
        limitNum = 0 // 0 = Không giới hạn số lượng, quét toàn bộ
      } else {
        limitNum = Math.max(1, parseInt(crawlLimit, 10) || 20)
      }

      setStatusText('Đang quét và lấy danh sách phương tiện...')
      const resultData = await crawlProfile({
        url: target,
        limit: limitNum,
        mediaType: mediaTypeFilter,
        platform: activePlatform,
        rangeStart: startNum,
        rangeEnd: endNum,
        taskId: crawlTaskId,
      })

      if (crawlCancelledRef.current) {
        onShowToast?.({ type: 'info', title: 'Đã dừng quét tài khoản' })
      } else if (resultData && resultData.media && resultData.media.length > 0) {
        setProfileResult(resultData)
        setResultSeq((seq) => seq + 1)
        setSelectedBatchIds({})
        // `notice`: chỉ quét được một phần (vd. Instagram đổi API mục Bài viết → chỉ có Reels)
        onShowToast?.({
          type: resultData.notice ? 'warning' : 'success',
          title: `Đã quét được ${resultData.media.length} tệp`,
          message: resultData.notice || (resultData.name ? `Từ tài khoản ${resultData.name}` : ''),
        })
      } else {
        onShowToast?.({
          type: 'warning',
          title: 'Không tìm thấy tệp công khai nào',
          message: 'Tài khoản có thể đang để riêng tư hoặc cần cookie đăng nhập (🍪).',
        })
      }
    } catch (err) {
      onShowToast?.(
        crawlCancelledRef.current
          ? { type: 'info', title: 'Đã dừng quét tài khoản' }
          : errorToast(err, { title: 'Không quét được tài khoản' })
      )
    } finally {
      clearInterval(elapsedTimer)
      crawlTaskRef.current = null
      setIsCrawling(false)
      setIsCancellingCrawl(false)
      setStatusText('')
    }
  }

  // Dừng thật tiến trình quét đang chạy phía Python
  const handleCancelCrawl = async () => {
    const taskId = crawlTaskRef.current
    if (!taskId) return
    crawlCancelledRef.current = true
    setIsCancellingCrawl(true)
    await cancelExtraction(taskId)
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

  const isCancelError = (taskId, msg) =>
    isCancelled(taskId) || msg.includes('cancelled') || msg.includes('hủy') || msg.includes('huỷ') || msg.includes('abort')

  const markTaskCancelled = (taskId) =>
    updateTask(taskId, {
      percent: 0,
      speed: '',
      eta: '',
      status: 'cancelled',
      phase: 'Đã hủy tải xuống',
      message: 'Đã hủy tải xuống và xoá sạch tệp dở dang',
    })

  // Kết thúc một tác vụ bằng lỗi — phân biệt "đã huỷ" với lỗi thật. Thẻ tiến trình
  // giữ nguyên văn lỗi (xem được qua "Chi tiết"), toast chỉ hiện câu ngắn gọn.
  const reportTaskError = (taskId, err, failedTitle = 'Tải thất bại') => {
    const errMsg = errorText(err, failedTitle)
    if (isCancelError(taskId, errMsg)) {
      markTaskCancelled(taskId)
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

  // Hủy một tác vụ tải và xoá sạch tệp dở dang của nó
  const handleCancelDownload = useStableCallback(async (taskId) => {
    if (!taskId) return
    markCancelled(taskId)
    try {
      await cancelDownload(taskId)
      markTaskCancelled(taskId)
      onShowToast?.({ type: 'info', title: 'Đã huỷ tải', message: 'Các tệp tải dở đã được xoá.' })
    } catch (err) {
      console.error('Cancel download error:', err)
    }
  })

  // Tải 1 tệp trong profile
  const handleDownloadProfileItem = async (item) => {
    const targetDir = await pickTargetDir('Đã huỷ tải vì chưa chọn thư mục lưu')
    if (targetDir === null) return

    const taskId = createTaskId()
    const isImage = item.type === 'image' || item.type === 'gif'
    startTask(taskId, {
      title: item.title || 'Tệp tải xuống',
      sourceKey: `item:${item.id}`,
      progress: {
        percent: 0,
        speed: '',
        eta: '',
        status: isImage ? 'downloading' : 'preparing',
        phase: isImage ? 'Đang tải ảnh...' : 'Đang chuẩn bị tải...',
        isIndeterminate: isImage,
      },
    })

    let unlisten = null
    try {
      try {
        unlisten = await onDownloadProgress((payload) => updateTask(taskId, payload), taskId)
      } catch (e) {
        console.warn('Cannot attach progress listener:', e)
      }

      if (!item.url) throw new Error('Mục này không có liên kết tải hợp lệ')

      let res
      if (isImage) {
        // Ảnh là liên kết CDN trực tiếp — tải thẳng, không cần cho qua yt-dlp
        res = await downloadDirectFile({
          url: item.url,
          filename: safeMediaTitle(item, 'image'),
          referer: profileResult?.url,
          destDir: targetDir,
          platform: profileResult?.platform || item.platform,
          taskId,
        })
      } else {
        res = await startNativeDownload({
          url: item.url,
          title: safeMediaTitle(item),
          destDir: targetDir,
          embedMetadata,
          embedThumbnail,
          useAria2c,
          concurrentFragments,
          videoFormat: videoContainer !== 'auto' ? videoContainer : undefined,
          taskId,
          platform: profileResult?.platform || item.platform,
        })
      }

      if (res?.success) {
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
            title: isImage ? (previews > 0 ? 'Đã lưu bản xem trước' : 'Đã lưu ảnh') : 'Đã tải xong video',
            name: res.file_name,
            message: previewNote(previews) || undefined,
          })
        )
      }
    } catch (err) {
      reportTaskError(taskId, err, isImage ? 'Tải ảnh thất bại' : 'Tải video thất bại')
    } finally {
      if (typeof unlisten === 'function') unlisten()
    }
  }

  // Danh tính cố định cho các ô lưới đã memo
  const handleDownloadItem = useStableCallback(handleDownloadProfileItem)
  const busyItemKey = useMemo(
    () => [...busyKeys].filter((key) => String(key).startsWith('item:')).sort().join('\n'),
    [busyKeys]
  )
  const handleToggleItem = useCallback((id) => {
    setSelectedBatchIds((prev) => ({ ...prev, [id]: !prev[id] }))
  }, [])

  // Chọn tất cả
  const handleToggleSelectAllProfile = () => {
    if (selectedProfileCount === profileMediaList.length) {
      setSelectedBatchIds({})
    } else {
      const all = {}
      profileMediaList.forEach((it) => {
        all[it.id] = true
      })
      setSelectedBatchIds(all)
    }
  }

  const isProfileBatchBusy = isSourceBusy('profile-batch')

  // Tải hàng loạt (thư mục riêng hoặc nén ZIP)
  const handleDownloadProfileBatch = async (asZip = false) => {
    const itemsToDownload = profileMediaList.filter((it) => selectedBatchIds[it.id])
    if (itemsToDownload.length === 0) {
      onShowToast?.({ type: 'warning', title: 'Hãy chọn ít nhất 1 tệp để tải' })
      return
    }

    const accountLabel = (profileResult?.handle || profileResult?.name || 'Profile').replace(/^@/, '')
    let customAlbumName = `${accountLabel}_Media`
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

    const targetDir = await pickTargetDir('Đã huỷ vì chưa chọn thư mục lưu')
    if (targetDir === null) return

    const videoItems = itemsToDownload.filter((it) => it.type === 'video')
    const imageItems = itemsToDownload.filter((it) => it.type === 'image' || it.type === 'gif')

    const albumName = customAlbumName
    const taskId = createTaskId()
    startTask(taskId, {
      title: `${asZip ? 'Nén ZIP' : 'Tải'}: ${itemsToDownload.length} tệp`,
      sourceKey: 'profile-batch',
      progress: {
        percent: 0,
        speed: '',
        eta: '',
        status: 'preparing',
        phase: `Chuẩn bị tải ${itemsToDownload.length} tệp...`,
      },
    })

    // Một tệp lỗi (link CDN hết hạn, video bị chặn...) không được làm hỏng cả lượt:
    // ghi lại rồi tải tiếp các tệp còn lại, cuối cùng nén/báo những gì đã tải được.
    const failures = []
    let failedCount = 0
    // Ảnh gốc đã bị xoá khỏi máy chủ nguồn, được thay bằng bản xem trước
    let previewCount = 0
    let unlisten = null
    try {
      let albumRes = null
      let albumFolder = null

      // CASE A: Chỉ có ảnh và người dùng chọn ZIP -> Tải ảnh và nén ZIP trực tiếp trong 1 lượt
      if (asZip && videoItems.length === 0) {
        try {
          unlisten = await onDownloadProgress((payload) => updateTask(taskId, payload), taskId)
        } catch (e) {
          console.warn('Cannot attach progress listener:', e)
        }

        const zipPayload = imageItems.map((it) => ({
          url: it.url,
          filename: safeMediaTitle(it),
          referer: profileResult?.url,
        }))

        albumRes = await downloadAlbumBatch({
          items: zipPayload,
          albumName,
          destDir: targetDir,
          asZip: true,
          taskId,
          platform: profileResult?.platform || itemsToDownload[0]?.platform,
        })

        if (isCancelled(taskId)) return

        if (albumRes && albumRes.success === false) {
          updateTask(taskId, {
            percent: 100,
            speed: '',
            eta: '',
            status: 'error',
            phase: 'Nén ZIP thất bại',
            filePath: albumRes.file_path,
            message: albumRes.message,
          })
          onShowToast?.({
            ...errorToast(albumRes.message, { title: 'Nén ZIP thất bại' }),
            action: openFolderAction(albumRes.file_path),
          })
          return
        }

        updateTask(taskId, {
          percent: 100,
          speed: '',
          eta: '',
          status: 'completed',
          phase: 'Hoàn tất',
          filePath: albumRes?.file_path,
          fileName: albumRes?.file_name,
          message: albumRes?.message,
        })
        const total = itemsToDownload.length
        const failedImages = failedCountOf(albumRes?.message)
        const previews = previewCountOf(albumRes?.message)
        onShowToast?.(
          savedToast(albumRes?.file_path, {
            type: failedImages > 0 || previews > 0 ? 'warning' : 'success',
            title: failedImages > 0 ? `Đã nén ZIP ${total - failedImages}/${total} tệp` : 'Đã nén ZIP xong',
            name: albumRes?.file_name,
            message:
              failedImages > 0
                ? `${failedImages} tệp không tải được — liên kết có thể đã hết hạn, hãy quét lại tài khoản.`
                : previewNote(previews) || undefined,
          })
        )
        return
      }

      // CASE B: Có video (chỉ video, hoặc cả ảnh + video) hoặc không chọn ZIP
      // Bước 1: Tải toàn bộ ảnh vào thư mục album (chưa nén ZIP)
      if (imageItems.length > 0) {
        const moreStepsFollow = asZip || videoItems.length > 0
        try {
          unlisten = await onDownloadProgress((payload) => {
            // Bước ảnh xong/lỗi chưa phải kết cục của cả lượt khi còn video / nén ZIP phía sau
            const stepDone = payload?.status === 'completed' || payload?.status === 'error'
            if (moreStepsFollow && stepDone) {
              updateTask(taskId, { ...payload, status: 'processing', filePath: undefined })
            } else {
              updateTask(taskId, payload)
            }
          }, taskId)
        } catch (e) {
          console.warn('Cannot attach progress listener:', e)
        }

        const imgPayload = imageItems.map((it) => ({
          url: it.url,
          filename: safeMediaTitle(it, 'image'),
          referer: profileResult?.url,
        }))

        try {
          albumRes = await downloadAlbumBatch({
            items: imgPayload,
            albumName,
            destDir: targetDir,
            asZip: false,
            taskId,
            platform: profileResult?.platform || imageItems[0]?.platform,
          })
          if (albumRes?.file_path) albumFolder = albumRes.file_path
          previewCount = previewCountOf(albumRes?.message)
          const failedImages = failedCountOf(albumRes?.message)
          if (failedImages > 0) {
            failedCount += failedImages
            failures.push({ label: `${failedImages} ảnh`, err: 'Liên kết ảnh có thể đã hết hạn hoặc bị chặn.' })
          }
        } catch (err) {
          if (isCancelError(taskId, errorText(err, '')) || !moreStepsFollow) throw err
          failedCount += imageItems.length
          failures.push({ label: `${imageItems.length} ảnh`, err })
        } finally {
          if (typeof unlisten === 'function') {
            unlisten()
            unlisten = null
          }
        }

        if (isCancelled(taskId)) return
      }

      if (asZip && !albumFolder) {
        // Chưa có thư mục album (không có ảnh, hoặc cả lượt ảnh đều lỗi): khởi tạo
        // thư mục để tải video vào đó
        const prepRes = await downloadAlbumBatch({
          items: [],
          albumName,
          destDir: targetDir,
          asZip: false,
          taskId,
          platform: profileResult?.platform,
        })
        if (prepRes?.file_path) {
          albumFolder = prepRes.file_path
        }
      }

      if (isCancelled(taskId)) return

      if (asZip && !albumFolder) {
        throw new Error('Không tạo được thư mục album để nén ZIP.')
      }

      // Bước 2: Tải các video (lưu thẳng vào albumFolder nếu có, để gom chung với ảnh)
      let lastVideoRes = null
      if (videoItems.length > 0) {
        const videoDestDir = albumFolder || targetDir
        // Mỗi video thường khởi chạy một process yt-dlp + ffmpeg.
        // maxParallelVideos điều chỉnh theo accelerate để tối ưu CPU.
        let nextVideoIndex = 0
        let completedVideos = 0
        const videoResults = new Array(videoItems.length)
        // Phần trăm của TỪNG video: thanh tiến trình hiển thị trung bình thay vì
        // nhảy qua lại giữa các video đang tải song song.
        const videoPercents = new Array(videoItems.length).fill(0)
        const averageVideoPercent = () =>
          (videoPercents.reduce((sum, p) => sum + p, 0) / videoItems.length) * 0.9
        // Tốc độ (byte/giây) của TỪNG video: ô "Tốc độ tải" là tổng các video đang
        // chạy, không phải tốc độ của riêng video vừa gửi sự kiện.
        const videoSpeeds = new Array(videoItems.length).fill(0)
        const totalVideoSpeed = () => formatSpeed(videoSpeeds.reduce((sum, v) => sum + v, 0))

        const downloadNextVideo = async () => {
          while (!isCancelled(taskId)) {
            const index = nextVideoIndex++
            if (index >= videoItems.length) return

            const item = videoItems[index]
            const vidTaskId = `${taskId}_vid_${index}`
            let videoUnlisten = null

            try {
              videoUnlisten = await onDownloadProgress((payload) => {
                videoPercents[index] = Math.max(videoPercents[index], Number(payload?.percent) || 0)
                // yt-dlp báo tốc độ "Unknown" thoáng qua khi đang tải: giữ số cũ thay
                // vì để tổng tụt xuống. Ghép tệp / xong / lỗi thì video đó không còn tải.
                if (payload?.speed || payload?.status !== 'downloading') {
                  videoSpeeds[index] = parseSpeed(payload?.speed)
                }
                // "completed"/"error" của MỘT video không phải trạng thái của cả lượt:
                // để nguyên sẽ làm thẻ báo "Hoàn tất" và ẩn nút Huỷ giữa chừng.
                const finishedOne = payload?.status === 'completed' || payload?.status === 'error'
                updateTask(taskId, {
                  ...payload,
                  percent: averageVideoPercent(),
                  speed: totalVideoSpeed(),
                  // Các video tải song song cùng ghi vào một thẻ: ETA của từng video
                  // làm ô "còn lại" nhảy qua lại. Để trống cho useDownloadTasks ước
                  // tính theo phần trăm tổng; video đang ghép tệp vẫn là "đang tải".
                  eta: '',
                  status: finishedOne || payload?.status === 'processing' ? 'downloading' : payload?.status,
                  filePath: undefined,
                  isIndeterminate: false,
                  phase: `Đang tải video [${index + 1}/${videoItems.length}]...`,
                })
              }, vidTaskId)

              if (!item.url) throw new Error('Mục này không có liên kết tải hợp lệ')
              const res = await startNativeDownload({
                url: item.url,
                title: safeMediaTitle(item),
                destDir: videoDestDir,
                embedMetadata,
                embedThumbnail,
                useAria2c,
                concurrentFragments,
                videoFormat: videoContainer !== 'auto' ? videoContainer : undefined,
                taskId: vidTaskId,
                platform: profileResult?.platform || item.platform,
              })
              if (!res?.success) throw new Error(res?.message || `Không tải được video thứ ${index + 1}`)
              videoResults[index] = res
            } catch (error) {
              if (!isCancelError(taskId, errorText(error, ''))) {
                failedCount++
                failures.push({ label: item.title || `Video ${index + 1}`, err: error })
              }
            } finally {
              if (typeof videoUnlisten === 'function') videoUnlisten()
              completedVideos++
              videoPercents[index] = 100
              videoSpeeds[index] = 0
              updateTask(taskId, (prev) => ({
                ...(prev || {}),
                percent: averageVideoPercent(),
                speed: totalVideoSpeed(),
                status: 'downloading',
                phase: `Đã xử lý ${completedVideos}/${videoItems.length} video`,
              }))
            }
          }
        }

        await Promise.all(
          Array.from(
            { length: Math.min(maxParallelVideos, videoItems.length) },
            () => downloadNextVideo()
          )
        )

        if (isCancelled(taskId)) return
        lastVideoRes = videoResults.filter(Boolean).pop() || null
      }

      if (isCancelled(taskId)) return

      const okCount = itemsToDownload.length - failedCount
      const failureDetail = failedCount > 0 ? formatFailures(failures) : ''
      const firstFailure = failures.length > 0 ? describeError(failures[0].err).title : ''

      // Bước 3: Nếu là chế độ ZIP -> nén toàn bộ thư mục (đã chứa cả ảnh và video) thành file ZIP
      if (asZip) {
        updateTask(taskId, {
          percent: 92,
          speed: '',
          eta: '',
          status: 'processing',
          phase: 'Đang nén toàn bộ tệp vào file ZIP...',
        })

        let zipRes
        try {
          zipRes = await downloadAlbumBatch({
            items: [],
            albumName,
            destDir: targetDir,
            albumDir: albumFolder,
            asZip: true,
            taskId,
            platform: profileResult?.platform,
          })
        } catch (err) {
          if (failures.length > 0 && !isCancelError(taskId, errorText(err, ''))) {
            throw new Error(`Không tải được tệp nào để nén ZIP. (Chi tiết: ${errorText(failures[0].err)})`, {
              cause: err,
            })
          }
          throw err
        }

        if (isCancelled(taskId)) return

        if (zipRes && zipRes.success === false) {
          updateTask(taskId, {
            percent: 100,
            speed: '',
            eta: '',
            status: 'error',
            phase: 'Nén ZIP thất bại',
            filePath: zipRes.file_path,
            message: zipRes.message,
          })
          onShowToast?.({
            ...errorToast(zipRes.message, { title: 'Nén ZIP thất bại' }),
            action: openFolderAction(zipRes.file_path),
          })
          return
        }

        const zipNote = previewNote(previewCount)
        const baseSummary = failedCount > 0 ? `Đã nén ZIP · ${failedCount} tệp lỗi` : zipRes?.message
        // Bước nén không biết bước tải ảnh đã thay bản xem trước: ghép câu báo vào thẻ
        const summary = zipNote ? `${baseSummary || ''} ${zipNote}`.trim() : baseSummary
        updateTask(taskId, {
          percent: 100,
          speed: '',
          eta: '',
          status: 'completed',
          phase: 'Hoàn tất',
          filePath: zipRes?.file_path,
          fileName: zipRes?.file_name,
          message: summary,
          detail: failureDetail,
        })
        onShowToast?.({
          ...savedToast(zipRes?.file_path, {
            type: failedCount > 0 || previewCount > 0 ? 'warning' : 'success',
            title: failedCount > 0 ? baseSummary : 'Đã nén ZIP xong',
            name: zipRes?.file_name,
            message:
              failedCount > 0
                ? `${firstFailure}. Bấm "Chi tiết" để xem từng tệp lỗi.`
                : previewNote(previewCount) || undefined,
          }),
          detail: failureDetail,
        })
        return
      }

      // Chế độ download bình thường không ZIP
      if (okCount <= 0) {
        throw new Error(
          failures.length > 0
            ? `Không tải được tệp nào. (Chi tiết: ${errorText(failures[0].err)})`
            : 'Không tải được tệp nào'
        )
      }
      const total = itemsToDownload.length
      const summary = failedCount > 0 ? `Đã tải ${okCount}/${total} tệp · ${failedCount} tệp lỗi` : `Đã tải xong ${total} tệp`
      const savedPath = albumFolder || lastVideoRes?.file_path || targetDir
      const note = previewNote(previewCount)
      updateTask(taskId, {
        percent: 100,
        speed: '',
        eta: '',
        status: 'completed',
        phase: 'Hoàn tất',
        filePath: savedPath,
        fileName: albumRes?.file_name || lastVideoRes?.file_name,
        message: note ? `${summary} · ${note}` : summary,
        detail: failureDetail,
      })
      onShowToast?.({
        ...savedToast(savedPath, {
          type: failedCount > 0 || note ? 'warning' : 'success',
          title: summary,
          // Video tải thẳng vào thư mục tải (không có thư mục album): tên tệp cuối
          // cùng không đại diện cho cả lượt nên không hiện
          message:
            failedCount > 0
              ? `${firstFailure}. Bấm "Chi tiết" để xem từng tệp lỗi.`
              : note || (albumFolder ? undefined : ''),
        }),
        detail: failureDetail,
      })
    } catch (err) {
      reportTaskError(taskId, err, asZip ? 'Nén ZIP thất bại' : 'Tải danh sách thất bại')
    } finally {
      if (typeof unlisten === 'function') unlisten()
    }
  }

  return (
    <div className="downloader-pane">
      {/* Header khu vực Tải theo tài khoản */}
      <div className="pane-header">
        <h2 className="pane-title">Tải theo tài khoản</h2>
        <div className="pane-toggle-group">
          <button
            type="button"
            className={`pane-toggle-btn ${mediaTypeFilter === 'all' ? 'active' : ''}`}
            onClick={() => setMediaTypeFilter('all')}
          >
            Tất cả
          </button>
          <button
            type="button"
            className={`pane-toggle-btn ${mediaTypeFilter === 'video' ? 'active' : ''}`}
            onClick={() => setMediaTypeFilter('video')}
          >
            <IconVideo className="w-3.5 h-3.5" />
            <span>Video</span>
          </button>
          <button
            type="button"
            className={`pane-toggle-btn ${mediaTypeFilter === 'image' ? 'active' : ''}`}
            onClick={() => setMediaTypeFilter('image')}
          >
            <IconImage className="w-3.5 h-3.5" />
            <span>Ảnh</span>
          </button>
          {/* Nút tùy chọn tải */}
          <button
            type="button"
            className={`pane-toggle-btn ${isOptionsOpen ? 'active' : ''}`}
            onClick={() => setIsOptionsOpen(!isOptionsOpen)}
            title="Tùy chọn tải: container, tăng tốc, metadata..."
          >
            <IconSettings className="w-3.5 h-3.5" />
            <span>Tùy chọn</span>
          </button>
        </div>
      </div>

      {/* Options bar (nếu mở) */}
      {isOptionsOpen && (
        <div className="download-options-inline-box" style={{ margin: '0 0 8px 0' }}>
          {/* Container pills — chỉ hiện với video */}
          {mediaTypeFilter !== 'image' && (
            <div style={{ display: 'flex', alignItems: 'center', gap: '4px', flexWrap: 'wrap' }}>
              <span style={{ fontSize: '11px', color: 'var(--text-muted)', minWidth: 'max-content' }}>Định dạng video:</span>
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
          )}
          <label className="checkbox-opt-label" title="Tải 8 mảnh HLS/DASH song song thay vì 4 — nhanh hơn trên mạng mạnh, tốn thêm chút RAM">
            <input
              type="checkbox"
              checked={accelerate}
              onChange={(e) => onAccelerateChange?.(e.target.checked)}
            />
            <span>Tăng tốc đa luồng {accelerate ? `(2 video song song, ${concurrentFragments} luồng/video)` : `(1 video, ${concurrentFragments} luồng)`}</span>
          </label>
          {mediaTypeFilter !== 'image' && (
            <>
              <label className="checkbox-opt-label" title="Ghi tiêu đề, tác giả, ngày đăng và chương vào tệp video (tệp âm thanh luôn được ghi)">
                <input
                  type="checkbox"
                  checked={embedMetadata}
                  onChange={(e) => onEmbedMetadataChange?.(e.target.checked)}
                />
                <span>Nhúng Metadata</span>
              </label>
              <label
                className={`checkbox-opt-label ${thumbnailLimit ? 'is-disabled' : ''}`}
                title={thumbnailLimit || 'Gắn ảnh bìa vào tệp video MP4 / MKV (tệp âm thanh luôn có ảnh bìa)'}
              >
                <input
                  type="checkbox"
                  checked={embedThumbnail && !thumbnailLimit}
                  disabled={Boolean(thumbnailLimit)}
                  onChange={(e) => onEmbedThumbnailChange?.(e.target.checked)}
                />
                <span>Nhúng Thumbnail</span>
              </label>
              <label className="checkbox-opt-label" title="Tải video bằng aria2c (8 kết nối) — cần cài aria2c">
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
            </>
          )}
        </div>
      )}

      {/* Form nhập liệu */}
      <div className="pane-input-section">
        <form onSubmit={handleStartCrawl} className="pane-form">
          <div className="input-group">
            <input
              type="text"
              className="pane-input"
              placeholder="Nhập @username hoặc link profile TikTok, Instagram, YouTube..."
              value={accountInput}
              onChange={(e) => {
                const val = e.target.value
                setAccountInput(val)
                if (!val.trim()) {
                  setProfileResult(null)
                  setSelectedBatchIds({})
                  clearFinishedTasks()
                  setStatusText('')
                }
              }}
              disabled={isCrawling}
            />
            {accountInput ? (
              <button
                type="button"
                className="input-inline-btn"
                onClick={handleClearAccount}
                title="Xóa tài khoản"
              >
                <IconClose className="w-3.5 h-3.5" />
              </button>
            ) : (
              <button
                type="button"
                className="input-inline-btn"
                onClick={handlePaste}
                title="Dán từ bộ nhớ tạm"
              >
                <IconPaste className="w-3.5 h-3.5" />
              </button>
            )}
          </div>

          <div className="pane-control-row" style={{ marginBottom: '8px' }}>
            <div className="pills-group">
              <span className="control-label-text">Nền tảng:</span>
              {[
                { id: 'auto', label: 'Tự động' },
                { id: 'facebook', label: 'Facebook' },
                { id: 'instagram', label: 'Instagram' },
                { id: 'x', label: 'X (Twitter)' },
                { id: 'tiktok', label: 'TikTok' },
                { id: 'youtube', label: 'YouTube' },
                { id: 'pinterest', label: 'Pinterest' },
                { id: 'reddit', label: 'Reddit' },
              ].map((p) => (
                <button
                  key={p.id}
                  type="button"
                  className={`minimal-pill ${selectedPlatform === p.id ? 'active' : ''}`}
                  onClick={() => setSelectedPlatform(p.id)}
                >
                  {p.label}
                </button>
              ))}
            </div>
          </div>

          <div className="pane-control-row">
            <div className="pills-group">
              <span className="control-label-text" title="Số BÀI ĐĂNG cần quét — mọi ảnh/video bên trong mỗi bài đều được lấy đủ">Số bài đăng:</span>
              {[
                { id: '20', label: '20' },
                { id: '50', label: '50' },
                { id: '100', label: '100' },
                { id: 'all', label: 'Tất cả' },
                { id: 'range', label: 'Khoảng' },
              ].map((item) => (
                <button
                  key={item.id}
                  type="button"
                  className={`minimal-pill ${crawlLimit === item.id ? 'active' : ''}`}
                  onClick={() => setCrawlLimit(item.id)}
                >
                  {item.label}
                </button>
              ))}

              {crawlLimit === 'range' && (
                <div className="range-box-inline">
                  <span>Từ</span>
                  <input
                    type="number"
                    className="range-input-clean"
                    value={rangeFrom}
                    onChange={(e) => setRangeFrom(e.target.value)}
                    min="1"
                    title="Số thứ tự bắt đầu"
                  />
                  <span>-</span>
                  <span>Đến</span>
                  <input
                    type="number"
                    className="range-input-clean"
                    value={rangeTo}
                    onChange={(e) => setRangeTo(e.target.value)}
                    min="1"
                    title="Số thứ tự kết thúc"
                  />
                </div>
              )}
            </div>

            <button
              type="submit"
              className="pane-submit-btn"
              disabled={isCrawling || !accountInput.trim()}
            >
              {isCrawling ? (
                <>
                  <span className="minimal-spinner" />
                  <span>{isCancellingCrawl ? 'Đang dừng...' : `Đang quét... ${elapsedCrawl}s`}</span>
                </>
              ) : (
                <>
                  <IconVideo className="w-3.5 h-3.5" />
                  <span>Quét tài khoản</span>
                </>
              )}
            </button>
            {isCrawling && !isCancellingCrawl && (
              <button
                type="button"
                className="pane-cancel-btn"
                onClick={handleCancelCrawl}
                title="Dừng tiến trình quét đang chạy"
              >
                ✕ Hủy
              </button>
            )}
          </div>

          {statusText && (
            <div className="status-progress-line">
              <span className="validation-hint">{statusText}</span>
              {isCrawling && (
                <div className="progress-track-small">
                  <div className="progress-fill is-indeterminate" />
                </div>
              )}
            </div>
          )}
        </form>
      </div>

      {/* Khu vực hiển thị kết quả Profile (Scrollable) */}
      <div className="pane-results-container">
        {/* Tiến trình của mọi lượt tải trong khung này — nằm ngoài khối kết quả để
            đóng kết quả không làm mất nút Huỷ của lượt tải đang chạy */}
        <DownloadTaskList
          tasks={downloadTasks}
          onCancel={handleCancelDownload}
          onDismiss={dismissTask}
          onShowToast={onShowToast}
        />

        {profileResult && (
          <div className="result-content-wrap">
            {/* Header hồ sơ tài khoản */}
            <div className="profile-summary-row">
              <div className="profile-info-block">
                {profileResult.avatar && (
                  <img
                    src={profileResult.avatar}
                    alt=""
                    className="profile-avatar-img"
                    onError={(e) => {
                      e.target.style.display = 'none'
                    }}
                  />
                )}
                <div>
                  <h3 className="profile-name-title">
                    {profileResult.name || accountInput}
                  </h3>
                  <p className="profile-sub-meta">
                    {profileResult.platform?.toUpperCase()} • {profileMediaList.length} tệp phương tiện
                  </p>
                </div>
              </div>

              <div className="profile-top-actions">
                <button
                  type="button"
                  className="minimal-small-btn"
                  onClick={handleToggleSelectAllProfile}
                >
                  {selectedProfileCount === profileMediaList.length ? 'Bỏ chọn' : 'Chọn tất cả'}
                </button>
                {profileMediaList.length > 10 && (
                  <button
                    type="button"
                    className="minimal-small-btn"
                    onClick={() => {
                      const batch = {}
                      profileMediaList.slice(0, 10).forEach((it) => {
                        batch[it.id] = true
                      })
                      setSelectedBatchIds(batch)
                    }}
                    title="Chọn nhanh 10 tệp đầu tiên"
                  >
                    10 đầu
                  </button>
                )}
                {profileMediaList.length > 20 && (
                  <button
                    type="button"
                    className="minimal-small-btn"
                    onClick={() => {
                      const batch = {}
                      profileMediaList.slice(0, 20).forEach((it) => {
                        batch[it.id] = true
                      })
                      setSelectedBatchIds(batch)
                    }}
                    title="Chọn nhanh 20 tệp đầu tiên"
                  >
                    20 đầu
                  </button>
                )}
                {selectedProfileCount > 0 && (
                  <>
                    <button
                      type="button"
                      className="minimal-small-btn"
                      onClick={() => handleDownloadProfileBatch(false)}
                      disabled={isProfileBatchBusy}
                      title="Tải toàn bộ tệp đã chọn trực tiếp vào thư mục riêng"
                    >
                      <span>📁 Tải thư mục ({selectedProfileCount})</span>
                    </button>
                    <button
                      type="button"
                      className="minimal-small-btn"
                      onClick={() => handleDownloadProfileBatch(true)}
                      disabled={isProfileBatchBusy}
                      title="Nén toàn bộ tệp đã chọn thành một file ZIP duy nhất"
                    >
                      <IconZip className="w-3 h-3" />
                      <span>Tải ZIP ({selectedProfileCount})</span>
                    </button>
                  </>
                )}
                <button
                  type="button"
                  className="icon-close-small"
                  onClick={() => setProfileResult(null)}
                  title="Đóng kết quả"
                >
                  <IconClose className="w-3.5 h-3.5" />
                </button>
              </div>
            </div>

            {/* Lưới tệp video/ảnh của tài khoản */}
            <ProfileGrid
              key={resultSeq}
              items={profileMediaList}
              selectedIds={selectedBatchIds}
              busyItemKey={busyItemKey}
              onToggle={handleToggleItem}
              onDownload={handleDownloadItem}
            />
          </div>
        )}

        {/* Trạng thái trống tối giản */}
        {!profileResult && (
          <div className="pane-empty-state">
            <p className="empty-subtle-hint">
              Nhập tài khoản hoặc kênh mạng xã hội để quét hàng loạt video và hình ảnh
            </p>
          </div>
        )}
      </div>
    </div>
  )
}

// Bản thân khung cũng chỉ vẽ lại khi props đổi: trước đây MỖI thông báo (toast) bật/tắt
// ở App lại vẽ lại cả hai khung kèm toàn bộ lưới kết quả.
export default memo(AccountDownloader)
