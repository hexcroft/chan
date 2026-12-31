package android.webkit

// HttpAuthHandler's constructor is package-private in the Android SDK.
internal class RecordingAuthHandler : HttpAuthHandler() {
    var cancellations = 0
    val answers = mutableListOf<Pair<String, String>>()

    override fun cancel() {
        cancellations++
    }

    override fun proceed(username: String, password: String) {
        answers += username to password
    }
}
