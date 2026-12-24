package ml.borg.app;

import android.app.NativeActivity;
import android.content.Intent;

/** The native activity, told about links that arrive while it is already open. */
public final class BorgActivity extends NativeActivity {
    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);
    }
}
