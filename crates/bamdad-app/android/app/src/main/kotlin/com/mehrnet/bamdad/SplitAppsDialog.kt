package com.mehrnet.bamdad

import android.app.Dialog
import android.content.Context
import android.content.Intent
import android.content.pm.ApplicationInfo
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.ColorDrawable
import android.graphics.drawable.Drawable
import android.graphics.drawable.GradientDrawable
import android.text.Editable
import android.text.InputType
import android.text.TextUtils
import android.text.TextWatcher
import android.util.Base64
import android.util.TypedValue
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.Window
import android.view.WindowManager
import android.widget.BaseAdapter
import android.widget.EditText
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ListView
import android.widget.TextView
import org.json.JSONArray
import org.json.JSONObject
import java.util.Locale
import kotlin.math.min

/**
 * Split-tunneling app picker. It is a custom Dialog rather than an AlertDialog
 * so its surface, rows, search field and actions use the same colors and
 * rounded geometry as the Slint pages.
 */
object SplitAppsDialog {
    private data class AppEntry(
        val packageName: String,
        val label: String,
        val system: Boolean,
        val icon: Drawable?,
    )

    private enum class Sort(val labelRes: Int) {
        NAME_ASC(R.string.sort_name_asc),
        NAME_DESC(R.string.sort_name_desc),
        PACKAGE_ASC(R.string.sort_package_asc),
        SYSTEM_FIRST(R.string.sort_system_first),
        USER_FIRST(R.string.sort_user_first),
        SELECTED_FIRST(R.string.sort_selected_first),
    }

    private data class Palette(
        val surface: Int,
        val surface2: Int,
        val border: Int,
        val text: Int,
        val muted: Int,
        val accent: Int,
        val accentInk: Int,
    )

    fun show(activity: MainActivity, current: String, accentName: String, theme: String) {
        val density = activity.resources.displayMetrics.density
        fun dp(value: Int) = (value * density).toInt()
        val palette = palette(accentName, theme)

        val packageManager = activity.packageManager
        val launcher = Intent(Intent.ACTION_MAIN).addCategory(Intent.CATEGORY_LAUNCHER)
        val apps = packageManager.queryIntentActivities(launcher, 0)
            .mapNotNull { it.activityInfo?.applicationInfo }
            .distinctBy { it.packageName }
            .filterNot { it.packageName == activity.packageName }
            .map { info ->
                AppEntry(
                    packageName = info.packageName,
                    label = packageManager.getApplicationLabel(info).toString(),
                    system = (info.flags and ApplicationInfo.FLAG_SYSTEM) != 0,
                    icon = runCatching { info.loadIcon(packageManager) }.getOrNull(),
                )
            }

        val selected = current
            .split(',')
            .map { it.trim() }
            .filter { it.isNotEmpty() && it != activity.packageName }
            .toMutableSet()

        var query = ""
        var sort = Sort.NAME_ASC
        val visible = mutableListOf<AppEntry>()
        var adapter: BaseAdapter? = null
        var counter: TextView? = null

        fun ordered(): List<AppEntry> {
            val needle = query.trim().lowercase(Locale.ROOT)
            val filtered = if (needle.isEmpty()) {
                apps
            } else {
                apps.filter {
                    it.label.lowercase(Locale.ROOT).contains(needle) ||
                        it.packageName.lowercase(Locale.ROOT).contains(needle)
                }
            }
            val comparator = when (sort) {
                Sort.NAME_ASC -> compareBy<AppEntry> { it.label.lowercase(Locale.ROOT) }
                Sort.NAME_DESC -> compareByDescending<AppEntry> { it.label.lowercase(Locale.ROOT) }
                Sort.PACKAGE_ASC -> compareBy { it.packageName }
                Sort.SYSTEM_FIRST -> compareByDescending<AppEntry> { it.system }
                    .thenBy { it.label.lowercase(Locale.ROOT) }
                Sort.USER_FIRST -> compareBy<AppEntry> { it.system }
                    .thenBy { it.label.lowercase(Locale.ROOT) }
                Sort.SELECTED_FIRST -> compareByDescending<AppEntry> { it.packageName in selected }
                    .thenBy { it.label.lowercase(Locale.ROOT) }
            }
            return filtered.sortedWith(comparator)
        }

        fun refresh() {
            visible.clear()
            visible.addAll(ordered())
            adapter?.notifyDataSetChanged()
            counter?.text = NativeLocale.string(activity, R.string.selected_count, selected.size)
        }

        val dialog = Dialog(activity)
        dialog.requestWindowFeature(Window.FEATURE_NO_TITLE)
        dialog.setCanceledOnTouchOutside(true)

        val root = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(18), dp(14), dp(18), dp(14))
            background = rounded(palette.surface, dp(18), palette.border)
        }

        // Header -----------------------------------------------------------------
        val title = text(activity, NativeLocale.string(activity, R.string.split_tunneling), 18f, palette.text, bold = true)
        val subtitle = text(
            activity,
            NativeLocale.string(activity, R.string.split_tunneling_subtitle),
            12f,
            palette.muted,
        )
        val titleColumn = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            addView(title)
            addView(subtitle)
        }
        val close = text(activity, "✕", 20f, palette.muted).apply {
            contentDescription = NativeLocale.string(activity, R.string.close_picker)
            gravity = Gravity.CENTER
            setPadding(dp(10), dp(2), dp(2), dp(2))
            isClickable = true
            setOnClickListener { dialog.dismiss() }
        }
        root.addView(
            LinearLayout(activity).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                addView(titleColumn, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))
                addView(close)
            },
        )

        // Search + sort ----------------------------------------------------------
        val search = EditText(activity).apply {
            hint = NativeLocale.string(activity, R.string.search_apps)
            setSingleLine(true)
            inputType = InputType.TYPE_CLASS_TEXT
            setTextColor(palette.text)
            setHintTextColor(palette.muted)
            textSize = 14f
            setPadding(dp(12), dp(8), dp(12), dp(8))
            background = rounded(palette.surface2, dp(10), palette.border)
        }
        search.addTextChangedListener(object : TextWatcher {
            override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) {}
            override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) {
                query = s?.toString().orEmpty()
                refresh()
            }

            override fun afterTextChanged(s: Editable?) {}
        })

        val sortButton = text(
            activity,
            "⇅ ${activity.getString(sort.labelRes)}",
            12f,
            palette.accent,
            bold = true,
        ).apply {
            gravity = Gravity.CENTER
            setPadding(dp(12), dp(9), dp(12), dp(9))
            background = rounded(palette.surface2, dp(10), palette.border)
            isClickable = true
            setOnClickListener {
                sort = Sort.values()[(sort.ordinal + 1) % Sort.values().size]
                text = "⇅ ${activity.getString(sort.labelRes)}"
                refresh()
            }
        }
        root.addView(
            LinearLayout(activity).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                setPadding(0, dp(12), 0, 0)
                addView(
                    search,
                    LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f),
                )
                addView(
                    sortButton,
                    LinearLayout.LayoutParams(
                        ViewGroup.LayoutParams.WRAP_CONTENT,
                        ViewGroup.LayoutParams.WRAP_CONTENT,
                    ).apply { marginStart = dp(8) },
                )
            },
        )

        // Selection actions ------------------------------------------------------
        val selectAll = text(activity, NativeLocale.string(activity, R.string.select_all), 12f, palette.accent, bold = true).apply {
            setPadding(dp(2), dp(8), dp(10), dp(8))
            isClickable = true
            setOnClickListener {
                visible.forEach { selected.add(it.packageName) }
                refresh()
            }
        }
        val clearAll = text(activity, NativeLocale.string(activity, R.string.clear), 12f, palette.muted, bold = true).apply {
            setPadding(dp(2), dp(8), dp(10), dp(8))
            isClickable = true
            setOnClickListener {
                visible.forEach { selected.remove(it.packageName) }
                refresh()
            }
        }
        val counterView = text(
            activity,
            NativeLocale.string(activity, R.string.selected_count, selected.size),
            12f,
            palette.muted,
        ).apply {
            gravity = Gravity.END
        }
        counter = counterView
        root.addView(
            LinearLayout(activity).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                addView(selectAll)
                addView(clearAll)
                addView(
                    counterView,
                    LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f),
                )
            },
        )

        // App list ---------------------------------------------------------------
        val list = ListView(activity).apply {
            divider = null
            dividerHeight = dp(4)
            setPadding(0, dp(4), 0, dp(4))
            clipToPadding = false
            isVerticalScrollBarEnabled = true
        }
        val screenHeight = activity.resources.displayMetrics.heightPixels
        val listHeight = min((screenHeight * 0.45).toInt(), dp(460)).coerceAtLeast(dp(220))
        root.addView(
            list,
            LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, listHeight),
        )

        adapter = object : BaseAdapter() {
            override fun getCount(): Int = visible.size
            override fun getItem(position: Int): Any = visible[position]
            override fun getItemId(position: Int): Long =
                visible[position].packageName.hashCode().toLong()

            override fun getView(position: Int, convertView: View?, parent: ViewGroup): View {
                val app = visible[position]
                val isSelected = app.packageName in selected
                val row = LinearLayout(activity).apply {
                    orientation = LinearLayout.HORIZONTAL
                    gravity = Gravity.CENTER_VERTICAL
                    setPadding(dp(8), dp(7), dp(8), dp(7))
                    background = rounded(
                        if (isSelected) palette.surface2 else Color.TRANSPARENT,
                        dp(10),
                        if (isSelected) palette.border else Color.TRANSPARENT,
                    )
                    isClickable = true
                    setOnClickListener {
                        if (!selected.add(app.packageName)) {
                            selected.remove(app.packageName)
                        }
                        refresh()
                    }
                }
                val icon = ImageView(activity).apply { setImageDrawable(app.icon) }
                row.addView(icon, LinearLayout.LayoutParams(dp(38), dp(38)))

                val texts = LinearLayout(activity).apply { orientation = LinearLayout.VERTICAL }
                texts.addView(
                    text(activity, app.label, 15f, palette.text).apply {
                        maxLines = 1
                        ellipsize = TextUtils.TruncateAt.END
                    },
                )
                texts.addView(
                    text(activity, app.packageName, 12f, palette.muted).apply {
                        maxLines = 1
                        ellipsize = TextUtils.TruncateAt.END
                    },
                )
                val textParams = LinearLayout.LayoutParams(
                    0,
                    ViewGroup.LayoutParams.WRAP_CONTENT,
                    1f,
                )
                textParams.marginStart = dp(12)
                row.addView(texts, textParams)

                val check = text(
                    activity,
                    if (isSelected) "✓" else "",
                    14f,
                    palette.accentInk,
                    bold = true,
                ).apply {
                    gravity = Gravity.CENTER
                    width = dp(24)
                    height = dp(24)
                    background = circle(
                        if (isSelected) palette.accent else Color.TRANSPARENT,
                        if (isSelected) palette.accent else palette.border,
                    )
                }
                row.addView(check)
                return row
            }
        }
        list.adapter = adapter

        // Footer -----------------------------------------------------------------
        val cancel = text(activity, NativeLocale.string(activity, R.string.cancel), 14f, palette.text, bold = true).apply {
            gravity = Gravity.CENTER
            setPadding(dp(18), dp(10), dp(18), dp(10))
            background = rounded(Color.TRANSPARENT, dp(10), palette.border)
            isClickable = true
            setOnClickListener { dialog.dismiss() }
        }
        val save = text(activity, NativeLocale.string(activity, R.string.save), 14f, palette.accentInk, bold = true).apply {
            gravity = Gravity.CENTER
            setPadding(dp(22), dp(10), dp(22), dp(10))
            background = rounded(palette.accent, dp(10), palette.accent)
            isClickable = true
            setOnClickListener {
                MainActivity.nativeLog("split apps picker: ${selected.size} selected, saving")
                MainActivity.nativeSplitAppsSelected(
                    selected.sorted().joinToString(", "),
                    details(activity, selected),
                )
                dialog.dismiss()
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
                dp(560),
            )
            dialog.window?.setLayout(width, ViewGroup.LayoutParams.WRAP_CONTENT)
        }
        refresh()
        dialog.show()
    }

    /** JSON metadata for the selected packages, used to render their icons in
     * the Settings summary without reopening the picker. */
    fun details(activity: MainActivity, selected: Set<String>): String {
        if (selected.isEmpty()) return "[]"
        val packageManager = activity.packageManager
        val launcher = Intent(Intent.ACTION_MAIN).addCategory(Intent.CATEGORY_LAUNCHER)
        val entries = packageManager.queryIntentActivities(launcher, 0)
            .mapNotNull { it.activityInfo?.applicationInfo }
            .distinctBy { it.packageName }
            .filter { it.packageName in selected }
        val array = JSONArray()
        for (info in entries) {
            val icon = info.loadIcon(packageManager)
            val entry = JSONObject()
                .put("package", info.packageName)
                .put("label", packageManager.getApplicationLabel(info).toString())
            val pixels = rgba(icon)
            if (pixels != null) {
                entry.put("w", pixels.first)
                entry.put("h", pixels.second)
                entry.put("rgba", pixels.third)
            }
            array.put(entry)
        }
        return array.toString()
    }

    /** 48x48 drawable as (width, height, base64 RGBA). Slint can upload the
     * pixels directly, so no PNG decoder is needed in Rust. */
    private fun rgba(drawable: Drawable): Triple<Int, Int, String>? = runCatching {
        val size = 48
        val bitmap = Bitmap.createBitmap(size, size, Bitmap.Config.ARGB_8888)
        val canvas = Canvas(bitmap)
        drawable.setBounds(0, 0, size, size)
        drawable.draw(canvas)
        val pixels = IntArray(size * size)
        bitmap.getPixels(pixels, 0, size, 0, 0, size, size)
        val bytes = ByteArray(size * size * 4)
        for (index in pixels.indices) {
            val color = pixels[index]
            bytes[index * 4] = ((color shr 16) and 0xFF).toByte()
            bytes[index * 4 + 1] = ((color shr 8) and 0xFF).toByte()
            bytes[index * 4 + 2] = (color and 0xFF).toByte()
            bytes[index * 4 + 3] = ((color ushr 24) and 0xFF).toByte()
        }
        Triple(size, size, Base64.encodeToString(bytes, Base64.NO_WRAP))
    }.getOrNull()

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
        if (bold) {
            setTypeface(Typeface.DEFAULT, Typeface.BOLD)
        }
    }

    private fun rounded(fill: Int, radius: Int, stroke: Int = 0): GradientDrawable =
        GradientDrawable().apply {
            shape = GradientDrawable.RECTANGLE
            setColor(fill)
            cornerRadius = radius.toFloat()
            if (stroke != 0) {
                setStroke(1, stroke)
            }
        }

    private fun circle(fill: Int, stroke: Int): GradientDrawable =
        GradientDrawable().apply {
            shape = GradientDrawable.OVAL
            setColor(fill)
            if (stroke != 0) {
                setStroke(1, stroke)
            }
        }

    private fun palette(accentName: String, theme: String): Palette {
        val light = theme == "light"
        val black = theme == "black"
        val surface = when {
            black -> Color.parseColor("#0a0c10")
            light -> Color.parseColor("#f7fbfd")
            else -> Color.parseColor("#1a2b3d")
        }
        val surface2 = when {
            black -> Color.parseColor("#12151b")
            light -> Color.parseColor("#d8e6f2")
            else -> Color.parseColor("#22374d")
        }
        val border = when {
            black -> Color.parseColor("#1b2028")
            light -> Color.parseColor("#c3d7e7")
            else -> Color.parseColor("#2b465d")
        }
        val text = when {
            black -> Color.parseColor("#f5f8fc")
            light -> Color.parseColor("#0f172a")
            else -> Color.parseColor("#eef4fb")
        }
        val muted = when {
            black -> Color.parseColor("#6c7888")
            light -> Color.parseColor("#6b7a8f")
            else -> Color.parseColor("#7b8a9f")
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
            surface = surface,
            surface2 = surface2,
            border = border,
            text = text,
            muted = muted,
            accent = Color.parseColor(if (light) lightAccent else deepAccent),
            accentInk = Color.parseColor(if (light) "#ffffff" else "#08111b"),
        )
    }
}
