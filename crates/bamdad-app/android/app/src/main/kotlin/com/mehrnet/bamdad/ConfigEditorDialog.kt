package com.mehrnet.bamdad

import android.app.Dialog
import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.Typeface
import android.graphics.drawable.ColorDrawable
import android.graphics.drawable.GradientDrawable
import android.text.Editable
import android.text.InputType
import android.text.Spannable
import android.text.Spanned
import android.text.TextWatcher
import android.text.style.ForegroundColorSpan
import android.text.style.StyleSpan
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.Window
import android.view.WindowManager
import android.util.Log
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast
import org.json.JSONObject
import kotlin.math.min

/**
 * Native Android code editor for configs. EditText supplies real scrolling and
 * soft wrapping; the custom subclass adds line numbers and Spannable syntax
 * highlighting on every edit. Styled like the Slint dialogs using the current
 * Bamdad theme/accent.
 */
object ConfigEditorDialog {
    private data class Palette(
        val surface: Int,
        val surface2: Int,
        val border: Int,
        val text: Int,
        val text2: Int,
        val muted: Int,
        val accent: Int,
        val accentInk: Int,
        val stringColor: Int,
        val numberColor: Int,
    )

    fun show(
        activity: MainActivity,
        id: String,
        name: String,
        text: String,
        accentName: String,
        theme: String,
    ) {
        val density = activity.resources.displayMetrics.density
        fun dp(value: Int) = (value * density).toInt()
        val palette = palette(accentName, theme)

        val dialog = Dialog(activity)
        dialog.requestWindowFeature(Window.FEATURE_NO_TITLE)
        dialog.setCanceledOnTouchOutside(true)

        val root = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(18), dp(14), dp(18), dp(14))
            background = rounded(palette.surface, dp(18), palette.border)
        }

        val title = text(activity, "Edit config · $name", 18f, palette.text, bold = true)
        val hint = text(
            activity,
            "Editing detaches this profile from its subscription and moves it to the Default group.",
            12f,
            palette.muted,
        )
        val close = text(activity, "✕", 20f, palette.muted).apply {
            gravity = Gravity.CENTER
            setPadding(dp(10), dp(2), dp(2), dp(2))
            isClickable = true
            setOnClickListener { dialog.dismiss() }
        }
        root.addView(
            LinearLayout(activity).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                addView(
                    LinearLayout(activity).apply {
                        orientation = LinearLayout.VERTICAL
                        addView(title)
                        addView(hint)
                    },
                    LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f),
                )
                addView(close)
            },
        )

        val editor = CodeEditText(activity, palette).apply {
            setText(text)
            setSelection(0)
            scrollTo(0, 0)
        }
        val screenHeight = activity.resources.displayMetrics.heightPixels
        val editorHeight = min((screenHeight * 0.62).toInt(), dp(650)).coerceAtLeast(dp(260))
        root.addView(
            editor,
            LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, editorHeight).apply {
                topMargin = dp(10)
            },
        )

        val cancel = Button(activity).apply {
            setText("Cancel")
            isAllCaps = false
            setTextColor(palette.text)
            textSize = 14f
            typeface = Typeface.DEFAULT_BOLD
            gravity = Gravity.CENTER
            setPadding(dp(18), 0, dp(18), 0)
            minHeight = dp(42)
            minWidth = 0
            backgroundTintList = null
            stateListAnimator = null
            background = rounded(Color.TRANSPARENT, dp(10), palette.border)
            isClickable = true
            setOnClickListener { dialog.dismiss() }
        }
        val save = Button(activity).apply {
            setText("Save")
            isAllCaps = false
            setTextColor(palette.accentInk)
            textSize = 14f
            typeface = Typeface.DEFAULT_BOLD
            gravity = Gravity.CENTER
            setPadding(dp(22), 0, dp(22), 0)
            minHeight = dp(42)
            minWidth = 0
            backgroundTintList = null
            stateListAnimator = null
            background = rounded(palette.accent, dp(10), palette.accent)
            isClickable = true
            setOnClickListener {
                val ok = runCatching {
                    MainActivity.nativeConfigEdited(id, editor.text.toString())
                }.getOrDefault(false)
                if (ok) {
                    dialog.dismiss()
                } else {
                    Toast.makeText(activity, "Invalid config — check the syntax", Toast.LENGTH_SHORT).show()
                }
            }
        }
        root.addView(
            LinearLayout(activity).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.END or Gravity.CENTER_VERTICAL
                setPadding(0, dp(12), 0, 0)
                addView(cancel)
                addView(
                    save,
                    LinearLayout.LayoutParams(
                        ViewGroup.LayoutParams.WRAP_CONTENT,
                        ViewGroup.LayoutParams.WRAP_CONTENT,
                    ).apply { marginStart = dp(8) },
                )
            },
        )

        dialog.setContentView(root)
        dialog.window?.apply {
            setBackgroundDrawable(ColorDrawable(Color.TRANSPARENT))
            setSoftInputMode(
                WindowManager.LayoutParams.SOFT_INPUT_ADJUST_RESIZE or
                    WindowManager.LayoutParams.SOFT_INPUT_STATE_HIDDEN,
            )
        }
        dialog.setOnShowListener {
            val width = min(
                (activity.resources.displayMetrics.widthPixels * 0.94f).toInt(),
                dp(720),
            )
            dialog.window?.setLayout(width, ViewGroup.LayoutParams.WRAP_CONTENT)
            editor.requestFocus()
        }
        dialog.show()
    }

    private class CodeEditText(context: Context, private val palette: Palette) :
        EditText(context) {
        private val density = resources.displayMetrics.density
        private val numberPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            color = palette.muted
            textSize = 11f * resources.displayMetrics.scaledDensity
            typeface = Typeface.MONOSPACE
            textAlign = Paint.Align.RIGHT
        }
        private val borderPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            color = palette.border
            strokeWidth = 1f * density
        }
        private val gutterPaint = Paint().apply { color = palette.surface2 }
        private var gutterWidth = 34
        private var highlighting = false
        private var gutterUpdating = false
        private var drewOnce = false

        init {
            setTextColor(palette.text)
            setHintTextColor(palette.muted)
            textSize = 13f
            typeface = Typeface.MONOSPACE
            gravity = Gravity.TOP or Gravity.START
            background = null
            isSingleLine = false
            setHorizontallyScrolling(false)
            setVerticalScrollBarEnabled(true)
            inputType = InputType.TYPE_CLASS_TEXT or
                InputType.TYPE_TEXT_FLAG_MULTI_LINE or
                InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
            setLineSpacing(0f, 1.08f)
            setPadding(gutterWidth + dp(8), dp(10), dp(10), dp(10))
            addTextChangedListener(object : TextWatcher {
                override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) {}
                override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) {}
                override fun afterTextChanged(s: Editable?) {
                    if (s == null || highlighting) return
                    updateGutter(s)
                    highlight(s)
                    invalidate()
                }
            })
            highlight(text)
            updateGutter(text)
        }

        private fun dp(value: Int) = (value * density).toInt()

        private fun updateGutter(content: CharSequence) {
            if (gutterUpdating) return
            gutterUpdating = true
            val lines = content.count { it == '\n' } + 1
            val digits = lines.toString().length.coerceAtLeast(2)
            val width = (digits * numberPaint.measureText("9")).toInt() + dp(18)
            if (width != gutterWidth) {
                gutterWidth = width
                setPadding(gutterWidth + dp(8), dp(10), dp(10), dp(10))
            }
            gutterUpdating = false
            Log.d("BamdadEditor", "gutter width=$gutterWidth lines=$lines")
        }

        override fun onDraw(canvas: Canvas) {
            super.onDraw(canvas)
            if (!drewOnce) {
                drewOnce = true
                Log.d("BamdadEditor", "draw h=$height gutter=$gutterWidth lines=${layout?.lineCount}")
            }
            canvas.drawRect(0f, 0f, gutterWidth.toFloat(), height.toFloat(), gutterPaint)
            canvas.drawLine(
                gutterWidth.toFloat(),
                0f,
                gutterWidth.toFloat(),
                height.toFloat(),
                borderPaint,
            )
            val layout = layout
            if (layout != null) {
                val top = totalPaddingTop - scrollY
                for (index in 0 until layout.lineCount) {
                    val start = layout.getLineStart(index)
                    if (index > 0 && start > 0 && text[start - 1] != '\n') continue
                    val line = text.substring(0, start).count { it == '\n' } + 1
                    val baseline = layout.getLineBaseline(index) + top
                    if (baseline >= 0 && baseline <= height) {
                        canvas.drawText(
                            line.toString(),
                            (gutterWidth - dp(7)).toFloat(),
                            baseline.toFloat(),
                            numberPaint,
                        )
                    }
                }
            }
        }

        override fun onScrollChanged(horiz: Int, vert: Int, oldHoriz: Int, oldVert: Int) {
            super.onScrollChanged(horiz, vert, oldHoriz, oldVert)
            invalidate()
        }

        private fun highlight(content: Editable) {
            highlighting = true
            try {
                val spans = content.getSpans(0, content.length, Any::class.java)
                for (span in spans) {
                    if (span is ForegroundColorSpan || span is StyleSpan) {
                        content.removeSpan(span)
                    }
                }
                for (token in tokenize(content)) {
                    val foreground = when (token.kind) {
                        Kind.KEY -> ForegroundColorSpan(palette.text)
                        Kind.STRING -> ForegroundColorSpan(palette.stringColor)
                        Kind.NUMBER -> ForegroundColorSpan(palette.numberColor)
                        Kind.KEYWORD -> ForegroundColorSpan(palette.accent)
                        Kind.COMMENT -> ForegroundColorSpan(palette.muted)
                        Kind.PUNCT -> ForegroundColorSpan(palette.text2)
                    }
                    content.setSpan(foreground, token.start, token.end, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE)
                    if (token.kind == Kind.KEY) {
                        content.setSpan(
                            StyleSpan(Typeface.BOLD),
                            token.start,
                            token.end,
                            Spanned.SPAN_EXCLUSIVE_EXCLUSIVE,
                        )
                    } else if (token.kind == Kind.COMMENT) {
                        content.setSpan(
                            StyleSpan(Typeface.ITALIC),
                            token.start,
                            token.end,
                            Spanned.SPAN_EXCLUSIVE_EXCLUSIVE,
                        )
                    }
                }
            } finally {
                highlighting = false
            }
        }
    }

    private enum class Kind { KEY, STRING, NUMBER, KEYWORD, COMMENT, PUNCT }

    private data class Token(val start: Int, val end: Int, val kind: Kind)

    private fun tokenize(value: CharSequence): List<Token> {
        val trimmed = value.trimStart()
        if (trimmed.startsWith("{")) return jsonTokens(value)
        val firstLine = value.lineSequence().firstOrNull { it.isNotBlank() }
        if (firstLine != null && firstLine.contains("://")) {
            val scheme = firstLine.substringBefore("://")
            if (scheme.isNotEmpty() && scheme.all { it.isLetterOrDigit() || it in "+-." }) {
                return urlTokens(value)
            }
        }
        return iniTokens(value)
    }

    private fun jsonTokens(value: CharSequence): List<Token> {
        val tokens = mutableListOf<Token>()
        val length = value.length
        var index = 0
        while (index < length) {
            val character = value[index]
            when {
                character == '"' -> {
                    val start = index
                    index++
                    while (index < length) {
                        if (value[index] == '\\') {
                            index = min(index + 2, length)
                        } else if (value[index] == '"') {
                            index++
                            break
                        } else {
                            index++
                        }
                    }
                    var look = index
                    while (look < length && value[look].isWhitespace() && value[look] != '\n') look++
                    val kind = if (look < length && value[look] == ':') Kind.KEY else Kind.STRING
                    tokens += Token(start, index, kind)
                }
                character == '-' || character.isDigit() -> {
                    val start = index
                    while (index < length && (
                        value[index].isDigit() ||
                            value[index] in listOf('-', '+', '.', 'e', 'E')
                        )
                    ) {
                        index++
                    }
                    tokens += Token(start, index, Kind.NUMBER)
                }
                character.isLetter() || character == '_' -> {
                    val start = index
                    while (index < length && (value[index].isLetterOrDigit() || value[index] == '_')) index++
                    val word = value.substring(start, index)
                    if (word == "true" || word == "false" || word == "null") {
                        tokens += Token(start, index, Kind.KEYWORD)
                    }
                }
                character == '#' ||
                    (character == '/' && index + 1 < length && value[index + 1] == '/') -> {
                    val start = index
                    while (index < length && value[index] != '\n') index++
                    tokens += Token(start, index, Kind.COMMENT)
                }
                character.isWhitespace() -> index++
                else -> {
                    tokens += Token(index, index + 1, Kind.PUNCT)
                    index++
                }
            }
        }
        return tokens
    }

    private fun iniTokens(value: CharSequence): List<Token> {
        val tokens = mutableListOf<Token>()
        var lineStart = 0
        while (lineStart <= value.length) {
            var lineEnd = value.indexOf('\n', lineStart)
            if (lineEnd < 0) lineEnd = value.length
            var start = lineStart
            while (start < lineEnd && value[start].isWhitespace()) start++
            val line = value.substring(start, lineEnd)
            if (line.isNotEmpty()) {
                when {
                    line.startsWith("#") || line.startsWith(";") -> {
                        tokens += Token(start, lineEnd, Kind.COMMENT)
                    }
                    line.startsWith("-----") -> {
                        tokens += Token(start, lineEnd, Kind.COMMENT)
                    }
                    line.startsWith("[") && line.contains("]") -> {
                        val end = start + line.indexOf(']') + 1
                        tokens += Token(start, end, Kind.KEYWORD)
                    }
                    line.all { it.isLetterOrDigit() || it in "+/=" } -> {
                        tokens += Token(start, lineEnd, Kind.STRING)
                    }
                    else -> {
                        val equal = line.indexOf('=')
                        if (equal >= 0) {
                            var keyEnd = start + equal
                            while (keyEnd > start && value[keyEnd - 1].isWhitespace()) keyEnd--
                            tokens += Token(start, keyEnd, Kind.KEY)
                            tokens += Token(start + equal, start + equal + 1, Kind.PUNCT)
                            var valueStart = start + equal + 1
                            while (valueStart < lineEnd && value[valueStart].isWhitespace()) valueStart++
                            var valueEnd = lineEnd
                            val comment = value.indexOf(" #", valueStart).let {
                                if (it < 0 || it > lineEnd) value.indexOf(" ;", valueStart) else it
                            }
                            if (comment in valueStart..lineEnd) valueEnd = comment
                            if (valueEnd > valueStart) {
                                val text = value.substring(valueStart, valueEnd).trimEnd()
                                val kind = when {
                                    text.startsWith("\"") || text.startsWith("'") -> Kind.STRING
                                    text.toDoubleOrNull() != null -> Kind.NUMBER
                                    text == "true" || text == "false" || text == "yes" || text == "no" -> Kind.KEYWORD
                                    else -> Kind.STRING
                                }
                                tokens += Token(valueStart, valueStart + text.length, kind)
                            }
                            if (comment in valueStart..lineEnd) {
                                tokens += Token(comment, lineEnd, Kind.COMMENT)
                            }
                        } else {
                            val wordEnd = line.indexOfFirst { it.isWhitespace() }.let {
                                if (it < 0) lineEnd else start + it
                            }
                            tokens += Token(start, wordEnd, Kind.KEYWORD)
                        }
                    }
                }
            }
            if (lineEnd >= value.length) break
            lineStart = lineEnd + 1
        }
        return tokens
    }

    private fun urlTokens(value: CharSequence): List<Token> {
        val tokens = mutableListOf<Token>()
        val line = value.toString()
        val schemeEnd = line.indexOf("://")
        if (schemeEnd < 0) return tokens
        tokens += Token(0, schemeEnd, Kind.KEYWORD)
        tokens += Token(schemeEnd, schemeEnd + 3, Kind.PUNCT)
        val restStart = schemeEnd + 3
        val hash = line.indexOf('#', restStart)
        val query = line.indexOf('?', restStart)
        val pathEnd = listOf(hash, query).filter { it >= 0 }.minOrNull() ?: line.length
        tokens += Token(restStart, pathEnd, Kind.STRING)
        if (query >= 0) {
            tokens += Token(query, query + 1, Kind.PUNCT)
            var index = query + 1
            val end = if (hash >= 0) hash else line.length
            while (index < end) {
                var next = line.indexOf('&', index).let { if (it < 0 || it > end) end else it }
                val equals = line.indexOf('=', index).let { if (it < 0 || it > next) -1 else it }
                if (equals >= 0) {
                    tokens += Token(index, equals, Kind.KEY)
                    tokens += Token(equals, equals + 1, Kind.PUNCT)
                    tokens += Token(equals + 1, next, Kind.STRING)
                } else {
                    tokens += Token(index, next, Kind.KEY)
                }
                index = next + 1
            }
        }
        if (hash >= 0) {
            tokens += Token(hash, hash + 1, Kind.PUNCT)
            tokens += Token(hash + 1, line.length, Kind.STRING)
        }
        return tokens
    }

    private fun text(
        context: Context,
        value: String,
        size: Float,
        color: Int,
        bold: Boolean = false,
    ): TextView = TextView(context).apply {
        text = value
        setTextColor(color)
        textSize = size
        if (bold) setTypeface(Typeface.DEFAULT, Typeface.BOLD)
    }

    private fun rounded(fill: Int, radius: Int, stroke: Int = 0): GradientDrawable =
        GradientDrawable().apply {
            shape = GradientDrawable.RECTANGLE
            setColor(fill)
            cornerRadius = radius.toFloat()
            if (stroke != 0) setStroke(1, stroke)
        }

    private fun palette(accentName: String, theme: String): Palette {
        val light = theme == "light"
        val black = theme == "black"
        val surface = when {
            black -> "#0a0c10"
            light -> "#f7fbfd"
            else -> "#1a2b3d"
        }
        val surface2 = when {
            black -> "#12151b"
            light -> "#d8e6f2"
            else -> "#22374d"
        }
        val border = when {
            black -> "#1b2028"
            light -> "#c3d7e7"
            else -> "#2b465d"
        }
        val text = when {
            black -> "#f5f8fc"
            light -> "#0f172a"
            else -> "#eef4fb"
        }
        val text2 = when {
            black -> "#9ba7b8"
            light -> "#475569"
            else -> "#a3b1c4"
        }
        val muted = when {
            black -> "#6c7888"
            light -> "#6b7a8f"
            else -> "#7b8a9f"
        }
        val deepAccent = when (accentName) {
            "blue" -> "#60a5fa"
            "red" -> "#f87171"
            "green" -> "#4ade80"
            "purple" -> "#a78bfa"
            "orange" -> "#fb923c"
            "pink" -> "#f472b6"
            "gray" -> "#94a3b8"
            else -> "#38bdf8"
        }
        val lightAccent = when (accentName) {
            "blue" -> "#2563eb"
            "red" -> "#dc2626"
            "green" -> "#16a34a"
            "purple" -> "#7c3aed"
            "orange" -> "#ea580c"
            "pink" -> "#db2777"
            "gray" -> "#475569"
            else -> "#0284c7"
        }
        return Palette(
            surface = Color.parseColor(surface),
            surface2 = Color.parseColor(surface2),
            border = Color.parseColor(border),
            text = Color.parseColor(text),
            text2 = Color.parseColor(text2),
            muted = Color.parseColor(muted),
            accent = Color.parseColor(if (light) lightAccent else deepAccent),
            accentInk = Color.parseColor(if (light) "#ffffff" else "#08111b"),
            stringColor = Color.parseColor(if (light) "#15803d" else "#34d399"),
            numberColor = Color.parseColor(if (light) "#b45309" else "#fbbf24"),
        )
    }
}
