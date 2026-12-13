package app.ember.bench

import android.app.Activity
import android.app.Dialog
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.text.InputType
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.inputmethod.EditorInfo
import android.view.WindowManager
import android.view.inputmethod.InputMethodManager
import android.widget.Button
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView

/**
 * Native text entry for every text field in the app.
 *
 * Why not Slint TextInput: on the owner's MagicPad 3 the GameActivity
 * IME path shows the keyboard but never delivers typed letters into
 * Slint fields (same failure in the previous app). A real Android
 * EditText owns the InputConnection, so Arabic/Latin keyboards,
 * autocorrect, paste, autofill and password managers all work.
 *
 * Slint fields are display-only tap targets; tapping one asks Rust,
 * which calls Bridge.showTextEntry. This overlay (EMBER-styled smoke
 * panel over the Slint surface) collects the value and returns it via
 * Bridge.nativeTextResult(fieldId, value, accepted). Rust then applies
 * it and chains focus (email -> password -> submit, TMDB -> save).
 */
object TextEntryOverlay {

    private var dialog: Dialog? = null
    private var editText: EditText? = null
    private var currentFieldId: String = ""

    fun isVisible(): Boolean = dialog != null

    /** Back press while the sheet is open cancels entry. */
    fun dismissAsCancel(): Boolean {
        if (dialog == null) return false
        finish(accepted = false)
        return true
    }

    /** Activity destroyed / sheet replaced: wipe secret, no callback. */
    fun dismissSilently() {
        editText?.setText("")
        dialog?.dismiss()
        dialog = null
        editText = null
    }

    fun show(
        activity: Activity,
        fieldId: String,
        label: String,
        initial: String,
        kind: String,
        hint: String,
        actionLabel: String,
    ) {
        // Replace any sheet already open (focus chaining email->password
        // reuses this path; the previous result was already delivered).
        dismissSilently()
        currentFieldId = fieldId
        val density = activity.resources.displayMetrics.density
        fun dp(v: Int): Int = (v * density).toInt()

        val dim = FrameLayout(activity).apply {
            setBackgroundColor(Color.parseColor("#B3050506"))
            isClickable = true
            isFocusable = true
        }

        val panel = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            layoutDirection = View.LAYOUT_DIRECTION_RTL
            setPadding(dp(24), dp(22), dp(24), dp(20))
            background = GradientDrawable().apply {
                cornerRadius = dp(22).toFloat()
                setColor(Color.parseColor("#F216161B"))
                setStroke(dp(1), Color.parseColor("#40F3EAD8"))
            }
        }

        val title = TextView(activity).apply {
            text = label
            textSize = 20f
            setTextColor(Color.parseColor("#F3EAD8"))
            typeface = Typeface.create(Typeface.DEFAULT, Typeface.BOLD)
            gravity = Gravity.START
        }
        panel.addView(
            title,
            LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            ),
        )

        val isSecret = kind == "password" || kind == "key"
        val input = EditText(activity).apply {
            setText(initial)
            setSelection(text.length)
            this.hint = hint
            textSize = 18f
            setTextColor(Color.parseColor("#F3EAD8"))
            setHintTextColor(Color.parseColor("#8A8578"))
            setPadding(dp(16), dp(14), dp(16), dp(14))
            background = GradientDrawable().apply {
                cornerRadius = dp(14).toFloat()
                setColor(Color.parseColor("#1AFFFFFF"))
                setStroke(dp(1), Color.parseColor("#F5A623"))
            }
            isSingleLine = true
            inputType = when (kind) {
                "email" ->
                    InputType.TYPE_CLASS_TEXT or
                        InputType.TYPE_TEXT_VARIATION_EMAIL_ADDRESS
                "password" ->
                    InputType.TYPE_CLASS_TEXT or
                        InputType.TYPE_TEXT_VARIATION_PASSWORD
                "key" ->
                    InputType.TYPE_CLASS_TEXT or
                        InputType.TYPE_TEXT_VARIATION_PASSWORD or
                        InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
                "url" ->
                    InputType.TYPE_CLASS_TEXT or
                        InputType.TYPE_TEXT_VARIATION_URI or
                        InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
                "search" ->
                    InputType.TYPE_CLASS_TEXT or
                        InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
                else -> InputType.TYPE_CLASS_TEXT
            }
            imeOptions = if (kind == "email") {
                EditorInfo.IME_ACTION_NEXT
            } else {
                EditorInfo.IME_ACTION_DONE
            }
            // Latin-structured values stay LTR even in the RTL sheet.
            if (kind == "email" || kind == "url" || kind == "key") {
                textDirection = View.TEXT_DIRECTION_LTR
                gravity = Gravity.START or Gravity.CENTER_VERTICAL
            }
            importantForAutofill = if (kind == "email" || kind == "password") {
                View.IMPORTANT_FOR_AUTOFILL_YES
            } else {
                // Never offer to save TMDB/server keys to a password manager.
                View.IMPORTANT_FOR_AUTOFILL_NO
            }
            setAutofillHints(
                *when (kind) {
                    "email" -> arrayOf(View.AUTOFILL_HINT_EMAIL_ADDRESS)
                    "password" -> arrayOf(View.AUTOFILL_HINT_PASSWORD)
                    else -> emptyArray()
                },
            )
            setOnEditorActionListener { _, actionId, _ ->
                if (actionId == EditorInfo.IME_ACTION_NEXT ||
                    actionId == EditorInfo.IME_ACTION_DONE ||
                    actionId == EditorInfo.IME_ACTION_GO ||
                    actionId == EditorInfo.IME_ACTION_SEARCH
                ) {
                    finish(accepted = true)
                    true
                } else {
                    false
                }
            }
        }
        editText = input
        panel.addView(
            input,
            LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            ).apply { topMargin = dp(16) },
        )

        val buttons = LinearLayout(activity).apply {
            orientation = LinearLayout.HORIZONTAL
            layoutDirection = View.LAYOUT_DIRECTION_RTL
        }

        val doneButton = Button(activity).apply {
            text = actionLabel
            textSize = 17f
            setTextColor(Color.parseColor("#1A1206"))
            typeface = Typeface.create(Typeface.DEFAULT, Typeface.BOLD)
            isAllCaps = false
            background = GradientDrawable().apply {
                cornerRadius = dp(14).toFloat()
                setColor(Color.parseColor("#F5A623"))
            }
            setOnClickListener { finish(accepted = true) }
        }
        buttons.addView(
            doneButton,
            LinearLayout.LayoutParams(0, dp(52), 1f),
        )

        if (isSecret) {
            val toggle = Button(activity).apply {
                text = "إظهار"
                textSize = 15f
                setTextColor(Color.parseColor("#CFC6B4"))
                isAllCaps = false
                background = GradientDrawable().apply {
                    cornerRadius = dp(14).toFloat()
                    setColor(Color.parseColor("#1AFFFFFF"))
                    setStroke(dp(1), Color.parseColor("#33F3EAD8"))
                }
                setOnClickListener {
                    val shown = input.inputType and
                        InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD != 0
                    val pos = input.selectionEnd
                    input.inputType = if (shown) {
                        InputType.TYPE_CLASS_TEXT or
                            InputType.TYPE_TEXT_VARIATION_PASSWORD
                    } else {
                        InputType.TYPE_CLASS_TEXT or
                            InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD
                    }
                    text = if (shown) "إظهار" else "إخفاء"
                    input.setSelection(pos.coerceIn(0, input.text.length))
                }
            }
            buttons.addView(
                toggle,
                LinearLayout.LayoutParams(dp(96), dp(52)).apply {
                    marginStart = dp(12)
                },
            )
        }

        val cancelButton = Button(activity).apply {
            text = "إلغاء"
            textSize = 16f
            setTextColor(Color.parseColor("#CFC6B4"))
            isAllCaps = false
            background = GradientDrawable().apply {
                cornerRadius = dp(14).toFloat()
                setColor(Color.parseColor("#1AFFFFFF"))
                setStroke(dp(1), Color.parseColor("#33F3EAD8"))
            }
            setOnClickListener { finish(accepted = false) }
        }
        buttons.addView(
            cancelButton,
            LinearLayout.LayoutParams(dp(96), dp(52)).apply {
                marginStart = dp(12)
            },
        )

        panel.addView(
            buttons,
            LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            ).apply { topMargin = dp(18) },
        )

        val screenWidth = activity.resources.displayMetrics.widthPixels
        val panelWidth = minOf(dp(560), screenWidth - dp(40))
        dim.addView(
            panel,
            FrameLayout.LayoutParams(
                panelWidth,
                ViewGroup.LayoutParams.WRAP_CONTENT,
                Gravity.CENTER,
            ),
        )

        // Own window: the Slint SurfaceView is z-order-on-top above all
        // window content (video compositing), so an in-window overlay
        // would be invisible/untouchable. A Dialog window sits above it.
        val dlg = Dialog(activity, android.R.style.Theme_Translucent_NoTitleBar)
        dlg.setContentView(
            dim,
            FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT,
            ),
        )
        dlg.setCancelable(false)
        dlg.window?.apply {
            setLayout(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT,
            )
            setSoftInputMode(
                WindowManager.LayoutParams.SOFT_INPUT_STATE_VISIBLE or
                    WindowManager.LayoutParams.SOFT_INPUT_ADJUST_RESIZE,
            )
            // Mirror FLAG_SECURE from the activity (login/PIN/key entry).
            val activityFlags = activity.window.attributes.flags
            if (activityFlags and WindowManager.LayoutParams.FLAG_SECURE != 0) {
                addFlags(WindowManager.LayoutParams.FLAG_SECURE)
            }
        }
        dialog = dlg
        dlg.show()
        Breadcrumbs.mark("text-entry-show-$fieldId")

        input.requestFocus()
        input.post {
            val imm = activity.getSystemService(Activity.INPUT_METHOD_SERVICE)
                as InputMethodManager
            imm.showSoftInput(input, InputMethodManager.SHOW_IMPLICIT)
        }
    }

    private fun finish(accepted: Boolean) {
        val fieldId = currentFieldId
        val value = if (accepted) editText?.text?.toString() ?: "" else ""
        // Wipe secrets from the widget before it leaves the hierarchy.
        editText?.setText("")
        val activity = dialog?.context as? Activity
        if (activity != null) {
            val imm = activity.getSystemService(Activity.INPUT_METHOD_SERVICE)
                as InputMethodManager
            editText?.windowToken?.let {
                imm.hideSoftInputFromWindow(it, 0)
            }
        }
        dialog?.dismiss()
        dialog = null
        editText = null
        Breadcrumbs.mark("text-entry-done-$fieldId-$accepted")
        Bridge.nativeTextResult(fieldId, value, accepted)
    }

}
