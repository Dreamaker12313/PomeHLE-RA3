/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
package org.libsdl.app;

import android.content.Context;
import android.os.Build;
import android.text.Editable;
import android.text.InputType;
import android.view.KeyEvent;
import android.view.View;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.widget.RelativeLayout;

/**
 * Drop-in replacement for SDL's {@link DummyEdit} that fixes Android soft
 * keyboard Backspace and IME editor-action handling without patching the
 * vendored SDL submodule.
 *
 * <p>SDL's default {@link SDLInputConnection} drops Backspace when:
 * <ul>
 *   <li>the IME calls {@code deleteSurroundingTextInCodePoints} (API 24+,
 *       not overridden by SDL so {@code updateText()} never runs),</li>
 *   <li>the IME calls {@code deleteSurroundingText} when the dummy buffer is
 *       empty or has no active selection (e.g. deleting pre-existing text), or</li>
 *   <li>the IME sends {@code KEYCODE_DEL} via {@code sendKeyEvent} with
 *       {@code SOURCE_UNKNOWN} (dropped by {@code SDLActivity.handleKeyEvent}).</li>
 * </ul>
 */
public final class PomeHleTextEdit extends DummyEdit {
    public PomeHleTextEdit(Context context) {
        super(context);
    }

    /**
     * Pre-installs this view as {@link SDLActivity#mTextEdit} before
     * {@code ShowTextInputTask} lazily allocates a plain {@link DummyEdit}.
     */
    public static void install(Context context) {
        if (SDLActivity.mLayout == null || SDLActivity.mTextEdit != null) {
            return;
        }
        PomeHleTextEdit edit = new PomeHleTextEdit(context);
        edit.setVisibility(View.GONE);
        RelativeLayout.LayoutParams params = new RelativeLayout.LayoutParams(1, 1);
        SDLActivity.mTextEdit = edit;
        SDLActivity.mLayout.addView(edit, params);
    }

    @Override
    public InputConnection onCreateInputConnection(EditorInfo outAttrs) {
        ic = new PomeHleInputConnection(this, true);
        outAttrs.inputType = InputType.TYPE_CLASS_TEXT
            | InputType.TYPE_TEXT_FLAG_MULTI_LINE;
        outAttrs.imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI
            | EditorInfo.IME_FLAG_NO_FULLSCREEN
            | EditorInfo.IME_ACTION_DONE;
        return ic;
    }

    private static final class PomeHleInputConnection extends SDLInputConnection {
        PomeHleInputConnection(View targetView, boolean fullEditor) {
            super(targetView, fullEditor);
        }

        private static void sendKey(int keyCode) {
            SDLActivity.onNativeKeyDown(keyCode);
            SDLActivity.onNativeKeyUp(keyCode);
        }

        private static int codePointCount(CharSequence s) {
            return s == null ? 0 : Character.codePointCount(s, 0, s.length());
        }

        @Override
        public boolean sendKeyEvent(KeyEvent event) {
            int code = event.getKeyCode();
            if (code == KeyEvent.KEYCODE_DEL) {
                if (event.getAction() == KeyEvent.ACTION_DOWN) {
                    Editable content = getEditable();
                    if (content != null && content.length() > 0) {
                        int end = content.length();
                        int prev = Character.offsetByCodePoints(content, end, -1);
                        content.delete(prev, end);
                        mCommittedText = content.toString();
                    }
                    sendKey(KeyEvent.KEYCODE_DEL);
                }
                return true;
            }
            if (code == KeyEvent.KEYCODE_ENTER) {
                if (event.getAction() == KeyEvent.ACTION_DOWN) {
                    if (!SDLActivity.onNativeSoftReturnKey()) {
                        sendKey(KeyEvent.KEYCODE_ENTER);
                    }
                }
                return true;
            }
            return super.sendKeyEvent(event);
        }

        @Override
        public boolean deleteSurroundingText(int beforeLength, int afterLength) {
            Editable content = getEditable();
            int beforeCp = codePointCount(content);
            boolean handled = super.deleteSurroundingText(beforeLength, afterLength);
            int afterCp = codePointCount(content);
            int deleted = Math.max(0, beforeCp - afterCp);
            if (beforeLength > deleted && afterLength == 0) {
                for (int i = deleted; i < beforeLength; i++) {
                    sendKey(KeyEvent.KEYCODE_DEL);
                }
                return true;
            }
            return handled;
        }

        @Override
        public boolean deleteSurroundingTextInCodePoints(int beforeLength, int afterLength) {
            if (Build.VERSION.SDK_INT < Build.VERSION_CODES.N) {
                return deleteSurroundingText(beforeLength, afterLength);
            }
            Editable content = getEditable();
            int beforeCp = codePointCount(content);
            boolean handled = super.deleteSurroundingTextInCodePoints(beforeLength, afterLength);
            updateText();
            int afterCp = codePointCount(content);
            int deleted = Math.max(0, beforeCp - afterCp);
            if (beforeLength > deleted && afterLength == 0) {
                for (int i = deleted; i < beforeLength; i++) {
                    sendKey(KeyEvent.KEYCODE_DEL);
                }
                return true;
            }
            return handled;
        }

        @Override
        public boolean performEditorAction(int editorAction) {
            switch (editorAction) {
                case EditorInfo.IME_ACTION_DONE:
                case EditorInfo.IME_ACTION_GO:
                case EditorInfo.IME_ACTION_SEND:
                case EditorInfo.IME_ACTION_SEARCH:
                case EditorInfo.IME_ACTION_NEXT:
                    if (!SDLActivity.onNativeSoftReturnKey()) {
                        sendKey(KeyEvent.KEYCODE_ENTER);
                    }
                    return true;
                default:
                    return super.performEditorAction(editorAction);
            }
        }
    }
}
