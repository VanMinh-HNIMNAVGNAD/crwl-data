import test from 'node:test'
import assert from 'node:assert/strict'
import { describeError, fileNameOf, previewCountOf, previewNote, shortenMiddle } from './messages.js'

const looksRaw = (text) => /ERROR:|Traceback|Stderr|--cookies|HTTP Error|\[youtube\]/.test(text)

test('lỗi yt-dlp tiếng Anh không bao giờ hiện nguyên văn ở tiêu đề / gợi ý', () => {
  const raw =
    'yt-dlp extract thất bại: ERROR: [youtube] dQw4w9WgXcQ: Sign in to confirm you’re not a bot. ' +
    'Use --cookies-from-browser or --cookies for the authentication. See  ' +
    'https://github.com/yt-dlp/yt-dlp/wiki/FAQ#how-do-i-pass-cookies-to-yt-dlp  for how to manually pass cookies.'
  const res = describeError(new Error(raw))
  assert.equal(res.title, 'Nội dung YouTube cần đăng nhập')
  assert.match(res.message, /Cookie/)
  assert.ok(!looksRaw(res.title) && !looksRaw(res.message))
  // Chi tiết gốc vẫn được giữ để xem khi cần
  assert.equal(res.detail, raw)
})

test('lỗi đăng nhập của Python giữ tên nền tảng, chi tiết tách riêng', () => {
  const raw =
    'Nội dung Instagram yêu cầu đăng nhập. Vui lòng vào Cookie Manager (🍪), chọn tab Instagram và dán ' +
    'cookie từ trình duyệt. (Chi tiết: Requested content is not available, rate-limit reached or login required)'
  const res = describeError(raw)
  assert.equal(res.title, 'Nội dung Instagram cần đăng nhập')
  assert.match(res.message, /tab Instagram/)
  assert.equal(res.detail, raw)
})

test('câu "cần đăng nhập hoặc bị chặn" của Rust được phân loại theo nguyên nhân thật', () => {
  const raw =
    'Nội dung yêu cầu đăng nhập hoặc bị chặn. Hãy mở Cookie Manager (🍪) để lưu cookie cho nền tảng này ' +
    'rồi thử lại. (Chi tiết: unable to download video data: HTTP Error 403: Forbidden)'
  assert.equal(describeError(raw).title, 'Máy chủ từ chối cho tải')
})

test('các nhóm lỗi thường gặp', () => {
  const cases = [
    ['Timeout: máy chủ bóc tách không phản hồi sau 120 giây. Hãy giảm số lượng cần quét rồi thử lại.', 'Quá thời gian chờ', /giảm số bài/],
    ['Python worker đã dừng đột ngột (exit status: 1). Stderr: Traceback (most recent call last):\n  File "x.py"', 'Bộ phân tích liên kết đang gặp sự cố', /Khởi động lại/],
    ["Không tìm thấy yt-dlp trên máy. Mở 'Công cụ' để kiểm tra, hoặc cài bằng: pipx install yt-dlp", 'Chưa cài yt-dlp', /Công cụ/],
    ['ERROR: Postprocessing: ffprobe and ffmpeg not found. Please install or provide the path using --ffmpeg-location', 'Chưa cài FFmpeg', /Công cụ/],
    ['Không thể khởi động Python worker #1: No such file or directory (os error 2)', 'Chưa cài Python 3', /Python 3/],
    ['Liên kết này là một danh sách «Mix» gồm 25 mục (playlist, kênh hoặc trang nhiều video), không phải một video đơn. Hãy dán liên kết vào khung ...', 'Liên kết là danh sách 25 video', /Tải theo tài khoản/],
    ['Không đọc được cookie từ trình duyệt đã chọn. Hãy chọn đúng trình duyệt. (Chi tiết: could not copy Chrome cookie database. See https://github.com/yt-dlp/yt-dlp/issues/7271)', 'Không đọc được cookie của trình duyệt', /Tắt Cookies/],
    ['ERROR: [youtube] abc: Video unavailable. This video has been removed by the uploader', 'Nội dung không còn tồn tại', /xoá/],
    ['ERROR: [generic] Unable to download webpage: <urlopen error [Errno -3] Temporary failure in name resolution>', 'Lỗi kết nối mạng', /Internet/],
    ['ERROR: [youtube] abc: Requested format is not available. Use --list-formats for a list of available formats', 'Định dạng đã chọn không còn khả dụng', /chất lượng khác/],
    ['Đã tải 3 tệp nhưng KHÔNG nén được ZIP (Lỗi ghi dữ liệu vào zip: No space left on device (os error 28)). Các tệp vẫn nằm trong thư mục: /tmp/a', 'Ổ đĩa đã đầy', /dung lượng/],
    ['Đã tải 3 tệp nhưng KHÔNG nén được ZIP (Lỗi tạo mục tệp trong zip: invalid name). Các tệp vẫn nằm trong thư mục: /tmp/a', 'Không nén được tệp ZIP', /thư mục album/],
    ['Không tạo được thư mục tải: Permission denied (os error 13)', 'Không có quyền ghi vào thư mục lưu', /thư mục lưu khác/],
    ['ERROR: [instagram] xyz: HTTP Error 429: Too Many Requests', 'Máy chủ đang giới hạn lượt truy cập', /vài phút/],
  ]
  for (const [raw, title, message] of cases) {
    const res = describeError(raw)
    assert.equal(res.title, title, raw)
    assert.match(res.message, message, raw)
    assert.ok(!looksRaw(res.title) && !looksRaw(res.message), raw)
  }
})

test('câu tiếng Việt vốn dễ hiểu được giữ nguyên ý, không kèm chi tiết', () => {
  const res = describeError('Video không có phụ đề cho ngôn ngữ đã chọn — yt-dlp không ghi được tệp phụ đề nào.')
  assert.deepEqual(res, {
    title: 'Video không có phụ đề cho ngôn ngữ đã chọn',
    message: 'yt-dlp không ghi được tệp phụ đề nào.',
    detail: '',
  })

  // Câu cụ thể của app thắng gợi ý chung của nhóm "hết hạn"
  const story = describeError(
    'Không thể trích xuất Facebook Story. Story có thể đã hết hạn (quá 24 giờ) hoặc bạn không có quyền xem. ' +
      'Hãy đảm bảo bạn đã đăng nhập Facebook trên trình duyệt.'
  )
  assert.equal(story.title, 'Không thể trích xuất Facebook Story')
  assert.match(story.message, /quá 24 giờ/)

  assert.deepEqual(describeError('Tải tệp thất bại — liên kết có thể đã hết hạn hoặc bị chặn. Hãy quét lại rồi thử.'), {
    title: 'Tải tệp thất bại',
    message: 'Liên kết có thể đã hết hạn hoặc bị chặn. Hãy quét lại rồi thử.',
    detail: '',
  })

  // Đường dẫn / ngoặc kỹ thuật không lọt vào câu hiển thị
  assert.equal(
    describeError('Không tìm thấy tệp phương tiện nào từ https://www.instagram.com/someone/').title,
    'Không tìm thấy tệp phương tiện nào từ liên kết này'
  )
})

test('câu có mã thoát / định danh nội bộ không được coi là dễ hiểu', () => {
  for (const raw of ['Tải thất bại (yt-dlp kết thúc với mã 1)', 'web_scraper không tìm được stream']) {
    const res = describeError(raw, { title: 'Tải thất bại', message: 'Thử lại.' })
    assert.deepEqual(res, { title: 'Tải thất bại', message: 'Thử lại.', detail: raw })
  }
})

test('lỗi lạ dùng tiêu đề dự phòng của nơi gọi, vẫn giữ chi tiết', () => {
  const raw = 'yt-dlp extract thất bại: ERROR: [generic] Unable to extract data; please report this issue'
  const res = describeError(raw, { title: 'Không phân tích được liên kết' })
  assert.equal(res.title, 'Không phân tích được liên kết')
  assert.ok(res.message.length > 0)
  assert.equal(res.detail, raw)

  const empty = describeError(null, { title: 'Tải thất bại', message: 'Thử lại.' })
  assert.deepEqual(empty, { title: 'Tải thất bại', message: 'Thử lại.', detail: '' })
})

test('fileNameOf / shortenMiddle', () => {
  assert.equal(fileNameOf('/home/a/Downloads/video.mp4'), 'video.mp4')
  assert.equal(fileNameOf('C:\\Users\\a\\Downloads\\album.zip'), 'album.zip')
  assert.equal(fileNameOf('/home/a/Downloads/Album/'), 'Album')
  assert.equal(fileNameOf(''), '')

  assert.equal(shortenMiddle('ngắn.mp4', 20), 'ngắn.mp4')
  const long = shortenMiddle('Một tiêu đề video rất rất dài để kiểm tra rút gọn_1080p.mp4', 30)
  assert.equal(Array.from(long).length, 30)
  assert.match(long, /…/)
  assert.ok(long.endsWith('.mp4'))
})

test('bài X nhạy cảm và lỗi quét Instagram có gợi ý riêng, không phải câu chung', () => {
  // Đúng câu engine Python trả về (page_media.X_SENSITIVE_LOGIN_MESSAGE)
  const blurred =
    'Bài đăng X (Twitter) này có nội dung nhạy cảm / giới hạn độ tuổi nên X chỉ hiện bản làm mờ — tải ảnh/video gốc ' +
    'yêu cầu đăng nhập. Hãy đăng nhập X trên trình duyệt (app tự dùng trình duyệt đang đăng nhập) hoặc dán cookie X ' +
    'vào Cookie Manager (🍪). Đã đăng nhập mà vẫn gặp: bật "Hiển thị nội dung có thể nhạy cảm" trong Cài đặt X.'
  const x = describeError(blurred)
  assert.equal(x.title, 'Bài X có nội dung nhạy cảm — cần đăng nhập')
  assert.match(x.message, /nhạy cảm/)

  // gallery.GalleryDlExtractor.instagram_outdated_message
  const ig =
    'Không quét được tài khoản Instagram này. Nếu tài khoản vẫn mở được trên trình duyệt thì Instagram vừa thay đổi ' +
    'cách trả dữ liệu và gallery-dl đang cài chưa theo kịp — mở Công cụ (⚙) → gallery-dl → "Bản mới nhất" rồi quét lại. ' +
    '(Chi tiết: NotFoundError: Requested user could not be found)'
  const res = describeError(ig)
  assert.equal(res.title, 'Không quét được tài khoản Instagram')
  assert.match(res.message, /Bản mới nhất/)
  assert.ok(!looksRaw(res.title) && !looksRaw(res.message))
})

test('gợi ý đăng nhập không còn bắt đổi trình duyệt ở mục "Cookies"', () => {
  const res = describeError('ERROR: [reddit] 6rrwyj: Account authentication is required. Use --cookies-from-browser or --cookies')
  assert.equal(res.title, 'Nội dung Reddit cần đăng nhập')
  assert.match(res.message, /Đăng nhập Reddit trên trình duyệt/)
})

test('thay đổi nền tảng 10/2026: câu thông báo của engine hiện đúng nguyên nhân', () => {
  // dispatcher._dns_blocked_error — DNS của nhà mạng / router trỏ tên miền về 127.0.0.1
  const dns = describeError(
    'Mạng của bạn đang chặn www.reddit.com — DNS trả về địa chỉ 127.0.0.1 nên app không kết nối được ' +
      '(trình duyệt vẫn vào được nếu nó dùng DNS-over-HTTPS). Hãy đổi DNS của máy hoặc router sang ' +
      '1.1.1.1 / 8.8.8.8, hoặc đặt proxy trong Cài đặt rồi thử lại.'
  )
  assert.equal(dns.title, 'Mạng của bạn đang chặn www.reddit.com')
  assert.match(dns.message, /1\.1\.1\.1/)

  // gallery.GalleryDlExtractor.platform_failure — Reddit chặn khách
  const reddit = describeError(
    'Reddit đã chặn truy cập khi chưa đăng nhập (chính sách mới từ 10/2026). Hãy đăng nhập Reddit trên trình duyệt ' +
      '(app tự dùng trình duyệt đang đăng nhập) rồi thử lại, hoặc mở Cookie Manager (🍪) → tab Reddit và dán cookie. ' +
      "(Chi tiết: [reddit][error] You've been blocked by network security.)"
  )
  assert.match(reddit.title, /^Reddit đã chặn truy cập khi chưa đăng nhập/)
  assert.match(reddit.message, /đăng nhập Reddit/)

  // dispatcher._site_changed_error — Facebook đổi cách nạp video khi đã đăng nhập
  const fb = describeError(
    'Facebook vừa thay đổi cách tải dữ liệu nên yt-dlp chưa đọc được liên kết này. Mở Công cụ (⚙) → yt-dlp → ' +
      '"Bản mới nhất" rồi thử lại; nếu vẫn lỗi thì bản sửa chưa phát hành, hãy thử lại sau vài ngày. ' +
      '(Chi tiết: Cannot parse data; please report this issue on  https://github.com/yt-dlp/yt-dlp/issues?q= )'
  )
  assert.equal(fb.title, 'Facebook vừa thay đổi cách tải dữ liệu nên yt-dlp chưa đọc được liên kết này')
  assert.match(fb.message, /Bản mới nhất/)
  assert.ok(!/cần đăng nhập/.test(fb.title))

  // Facebook 24/10: phải giả dạng Firefox mới đọc được mà thiếu curl_cffi — câu của engine
  // Python (phân tích) và của Rust (tải) đều ra cùng một hướng dẫn cài đặt
  for (const action of ['đọc được liên kết này', 'tải được video này']) {
    const missing = describeError(
      `Facebook vừa thay đổi cách tải dữ liệu: yt-dlp phải giả dạng trình duyệt Firefox mới ${action} nhưng ` +
        'Python đang chạy yt-dlp thiếu thư viện curl_cffi. Hãy cài: pip install --upgrade curl_cffi (yt-dlp cài ' +
        'bằng pipx: pipx inject yt-dlp curl_cffi) rồi thử lại. (Chi tiết: Cannot parse data; please report this ' +
        'issue on  https://github.com/yt-dlp/yt-dlp/issues?q= )'
    )
    assert.equal(missing.title, 'Cần cài thư viện curl_cffi cho yt-dlp')
    assert.match(missing.message, /^Facebook vừa đổi cách tải dữ liệu/)
    assert.match(missing.message, /pip install --upgrade curl_cffi/)
    assert.ok(!/cần đăng nhập|Bản mới nhất/.test(`${missing.title} ${missing.message}`))
  }

  // TikTok mã 10204: video bị giới hạn theo quốc gia, không phải lỗi đăng nhập
  const tiktok = describeError(
    'yt-dlp extract thất bại: ERROR: [TikTok] 6748451240264420610: Your IP address is blocked from accessing this post'
  )
  assert.equal(tiktok.title, 'Nội dung bị chặn theo khu vực')
})

// Câu phải khớp đúng thông báo của backend (downloader.rs: batch_summary / download_direct_file)
test('nhận ra ảnh gốc bị xoá khỏi máy chủ và đã thay bằng bản xem trước', () => {
  const album =
    'Đã tải thành công 8 tệp vào thư mục album! 2 tệp gốc đã bị xoá khỏi máy chủ nguồn — đã lấy bản xem trước ' +
    '(độ phân giải thấp hơn, tên tệp có đuôi "_preview").'
  assert.equal(previewCountOf(album), 2)
  const single =
    'Đã tải anh_preview.webp — ảnh gốc đã bị xoá khỏi máy chủ nguồn, đây là bản xem trước (độ phân giải thấp hơn).'
  assert.equal(previewCountOf(single), 1)
  assert.equal(previewCountOf('Đã tải thành công 8 tệp vào thư mục album!'), 0)
  assert.equal(previewCountOf('Đã tải xong anh.jpg'), 0)
  assert.equal(previewCountOf(undefined), 0)
  assert.equal(previewNote(0), '')
  assert.match(previewNote(1), /^Ảnh gốc đã bị xoá/)
  assert.match(previewNote(2), /^2 ảnh gốc đã bị xoá/)
})
