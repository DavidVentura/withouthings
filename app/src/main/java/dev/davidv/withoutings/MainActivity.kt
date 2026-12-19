package dev.davidv.withoutings

import android.Manifest
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.os.Environment
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalLifecycleOwner
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.viewmodel.compose.viewModel
import androidx.navigation.NavHostController
import androidx.navigation.compose.NavHost
import androidx.navigation.NavType
import androidx.navigation.compose.composable
import androidx.navigation.navArgument
import androidx.navigation.compose.currentBackStackEntryAsState
import androidx.navigation.compose.rememberNavController
import dev.davidv.withoutings.ble.PairingSession
import dev.davidv.withoutings.ble.PairingStage
import dev.davidv.withoutings.ble.WatchConnectionService
import dev.davidv.withoutings.ui.ActivitiesScreen
import dev.davidv.withoutings.ui.NotificationRuleScreen
import dev.davidv.withoutings.ui.NotificationRulesScreen
import dev.davidv.withoutings.ui.AfibAlertScreen
import dev.davidv.withoutings.ui.ActivityDetailScreen
import dev.davidv.withoutings.ui.AppSettingsScreen
import dev.davidv.withoutings.ui.BottomNav
import dev.davidv.withoutings.ble.LocationRecorder
import dev.davidv.withoutings.ui.EcgDetailScreen
import dev.davidv.withoutings.ui.FlashDumpCard
import dev.davidv.withoutings.ui.LIVE_ECG_HZ
import dev.davidv.withoutings.ui.LiveEcgScreen
import dev.davidv.withoutings.ui.LiveWorkoutScreen
import dev.davidv.withoutings.ui.MetricScreen
import dev.davidv.withoutings.ui.MetricStyle
import dev.davidv.withoutings.ui.NowScreen
import dev.davidv.withoutings.ui.PairingScreen
import dev.davidv.withoutings.ui.RecordedEntry
import dev.davidv.withoutings.ui.RouteSettings
import dev.davidv.withoutings.ui.SleepScreen
import dev.davidv.withoutings.ui.StorageScreen
import dev.davidv.withoutings.ui.Tab
import dev.davidv.withoutings.ui.TileSource
import dev.davidv.withoutings.ui.TrendsScreen
import dev.davidv.withoutings.ui.WatchActivitiesScreen
import dev.davidv.withoutings.ui.WatchScreensScreen
import dev.davidv.withoutings.ui.WatchSensorsScreen
import dev.davidv.withoutings.ui.WatchTab
import dev.davidv.withoutings.ui.WatchUserScreen
import dev.davidv.withoutings.ui.WatchViewModel
import dev.davidv.withoutings.ui.theme.WithoutingsTheme
import kotlinx.coroutines.delay

private object Routes {
    const val ACTIVITY = "activity"
    const val LIVE = "live"
    const val SLEEP = "sleep"
    const val ECG = "ecg"
    const val AFIB_ALERT = "afib-alert"
    const val LIVE_ECG = "live-ecg"
    const val SETTINGS = "settings"
    const val METRIC = "metric"
    const val WATCH_USER = "watch-user"
    const val WATCH_SENSORS = "watch-sensors"
    const val WATCH_ACTIVITIES = "watch-activities"
    const val WATCH_SCREENS = "watch-screens"
    const val NOTIFICATION_RULES = "notification-rules"
    const val NEW_NOTIFICATION_RULE = "notification-rule/new"
    const val NOTIFICATION_RULE = "notification-rule/{id}"
    fun notificationRule(id: Long) = "notification-rule/$id"
}

private const val CLOCK_TICK_MS = 1_000L

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContent { WithoutingsTheme { App() } }
    }
}

@Composable
private fun App(model: WatchViewModel = viewModel()) {
    val context = LocalContext.current
    val settings = remember { Settings(context) }
    var configured by remember { mutableStateOf(settings.configured) }
    var radio by remember { mutableStateOf(false) }

    val permissions = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions()
    ) { granted ->
        radio = granted[Manifest.permission.BLUETOOTH_CONNECT] == true &&
            granted[Manifest.permission.BLUETOOTH_SCAN] == true
    }

    LaunchedEffect(Unit) {
        permissions.launch(
            arrayOf(
                Manifest.permission.BLUETOOTH_CONNECT,
                Manifest.permission.BLUETOOTH_SCAN,
                Manifest.permission.POST_NOTIFICATIONS,
            )
        )
    }

    val lifecycleOwner = LocalLifecycleOwner.current
    var storage by remember { mutableStateOf(Environment.isExternalStorageManager()) }
    DisposableEffect(lifecycleOwner) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_RESUME) {
                storage = Environment.isExternalStorageManager()
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose { lifecycleOwner.lifecycle.removeObserver(observer) }
    }

    if (!storage) {
        StorageScreen {
            context.startActivity(
                Intent(
                    android.provider.Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION,
                    Uri.fromParts("package", context.packageName, null),
                )
            )
        }
        return
    }

    LaunchedEffect(configured, radio) {
        if (configured && radio) WatchConnectionService.start(context)
    }

    if (!configured) {
        Pairing(settings, radio) { configured = true }
        return
    }

    DisposableEffect(lifecycleOwner) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_RESUME) model.requestRefresh()
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose { lifecycleOwner.lifecycle.removeObserver(observer) }
    }

    Navigation(
        model,
        rememberNavController(),
        onUnpair = {
            settings.forgetWatch()
            WatchConnectionService.stop(context)
            configured = false
        },
        onFactoryReset = {
            val mac = settings.mac
            model.unpair {
                if (mac != null) settings.forgetWatchAndKey(mac)
                WatchConnectionService.stop(context)
                configured = false
            }
        },
    )
}

@Composable
private fun Pairing(settings: Settings, radio: Boolean, onPaired: () -> Unit) {
    val context = LocalContext.current
    val devices by PairingSession.devices.collectAsState()
    val stage by PairingSession.stage.collectAsState()

    LaunchedEffect(radio) { if (radio) PairingSession.startScan(context) }
    DisposableEffect(Unit) {
        onDispose {
            PairingSession.stopScan(context)
            PairingSession.reset()
        }
    }
    LaunchedEffect(stage) {
        val paired = stage as? PairingStage.Paired ?: return@LaunchedEffect
        settings.select(paired.mac, paired.secret)
        onPaired()
    }

    PairingScreen(
        devices = devices,
        stage = stage,
        known = settings.knownWatches.size,
        onPair = {
            PairingSession.pair(context, it, settings.accountId, settings.knownWatches)
        },
        onRescan = { PairingSession.startScan(context) },
    )
}

/**
 * The permission is asked for from here rather than when a session starts: by
 * then the phone may be in a pocket with the app closed, and a dialog nobody
 * is there to answer is a route lost.
 */
@Composable
private fun rememberRouteSettings(): RouteSettings {
    val context = LocalContext.current
    val settings = remember { Settings(context) }
    var recording by remember { mutableStateOf(settings.routes) }
    var permitted by remember { mutableStateOf(LocationRecorder.permitted(context)) }
    var tiles by remember { mutableStateOf(settings.tiles) }
    var tileUrl by remember { mutableStateOf(settings.tileUrl) }

    val ask = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions()
    ) { granted ->
        permitted = granted[Manifest.permission.ACCESS_FINE_LOCATION] == true
        settings.routes = permitted
        recording = permitted
        WatchConnectionService.setRoutes(context)
    }

    return RouteSettings(
        recording = recording,
        permitted = permitted,
        tiles = tiles,
        tileUrl = tileUrl,
        onRecording = { wanted ->
            if (wanted && !LocationRecorder.permitted(context)) {
                recording = true
                ask.launch(
                    arrayOf(
                        Manifest.permission.ACCESS_FINE_LOCATION,
                        Manifest.permission.ACCESS_COARSE_LOCATION,
                    )
                )
                return@RouteSettings
            }
            recording = wanted
            settings.routes = wanted
            WatchConnectionService.setRoutes(context)
        },
        onTiles = { wanted ->
            tiles = wanted
            settings.tiles = wanted
        },
        onTileUrl = { url ->
            tileUrl = url
            settings.tileUrl = url
        },
    )
}

@Composable
private fun Navigation(
    model: WatchViewModel,
    nav: NavHostController,
    onUnpair: () -> Unit,
    onFactoryReset: () -> Unit,
) {
    val context = LocalContext.current
    val settings = remember { Settings(context) }
    val state by model.state.collectAsState()
    val window by model.window.collectAsState()
    val startedAt by model.stopwatchStartedAt.collectAsState()
    val elapsed by model.elapsed.collectAsState()
    val metricStyle by model.metricStyle.collectAsState()
    val metricWindow by model.metricWindow.collectAsState()
    val metricSeries by model.metricSeries.collectAsState()
    val selected by model.selectedActivity.collectAsState()
    val selectedTotals by model.selectedTotals.collectAsState()
    val selectedRoute by model.selectedRoute.collectAsState()
    // Null while the setting is off, which is what keeps a route drawn on its
    // own rather than over anything fetched.
    val tileSource = remember(settings.tiles, settings.tileUrl) {
        if (settings.tiles) TileSource(context, settings.tileUrl) else null
    }
    val ecg by model.ecg.collectAsState()
    val afibAlert by model.afibAlert.collectAsState()
    val ecgWindow by model.ecgWindow.collectAsState()
    val liveWindow by model.liveWindow.collectAsState()
    val night by model.night.collectAsState()
    val saving by model.save.collectAsState()
    val nightWindow by model.nightWindow.collectAsState()

    var nowMs by remember { mutableLongStateOf(System.currentTimeMillis()) }
    LaunchedEffect(Unit) {
        while (true) {
            nowMs = System.currentTimeMillis()
            delay(CLOCK_TICK_MS)
        }
    }

    val activeStartedAt = state.snapshot?.activeWorkout?.startedAtMs
    LaunchedEffect(activeStartedAt) {
        val onLive = nav.currentBackStackEntry?.destination?.route == Routes.LIVE
        when {
            activeStartedAt != null && !onLive -> nav.navigate(Routes.LIVE)
            activeStartedAt == null && onLive -> nav.popBackStack()
        }
    }

    LaunchedEffect(state.link) {
        if (state.link == LinkState.Ready) {
            model.requestDeviceConfig()
            model.requestScreens()
        }
    }

    val measuring = state.snapshot?.measuring == true
    LaunchedEffect(measuring) {
        if (measuring) nav.navigate(Routes.LIVE_ECG)
    }

    val entry by nav.currentBackStackEntryAsState()
    val tab = Tab.entries.firstOrNull { it.route == entry?.destination?.route }

    fun selectTab(target: Tab) {
        nav.navigate(target.route) {
            popUpTo(Tab.Now.route) { this.saveState = true }
            launchSingleTop = true
            restoreState = true
        }
    }

    Column(Modifier.fillMaxSize()) {
        NavHost(
            nav,
            startDestination = Tab.Now.route,
            modifier = Modifier.weight(1f),
        ) {
            composable(Tab.Now.route) {
                DisposableEffect(Unit) {
                    model.watchCharging(true)
                    onDispose { model.watchCharging(false) }
                }
                NowScreen(
                    state = state,
                    nowMs = nowMs,
                    onOpenMetric = {
                        model.showMetric(it)
                        nav.navigate(Routes.METRIC)
                    },
                    onOpenSleep = {
                        model.showNight()
                        nav.navigate(Routes.SLEEP)
                    },
                    onOpenActivities = { selectTab(Tab.Activity) },
                    onOpenActivity = {
                        model.showActivity(it)
                        nav.navigate(Routes.ACTIVITY)
                    },
                    onOpenLive = { nav.navigate(Routes.LIVE) },
                    onStartWorkout = { model.startWorkout(it) },
                    onOpenSettings = { nav.navigate(Routes.SETTINGS) },
                )
            }

            composable(Tab.Activity.route) {
                ActivitiesScreen(
                    entries = state.activityLog,
                    recordings = state.ecgs,
                    alerts = state.afibEpisodes.filter { it.alerted == true },
                    dailySteps = state.dailySteps,
                    nowMs = nowMs,
                    onSelect = {
                        model.showActivity(it)
                        nav.navigate(Routes.ACTIVITY)
                    },
                    onSelectEcg = {
                        model.showEcg(it.id)
                        nav.navigate(Routes.ECG)
                    },
                    onSelectAlert = {
                        model.showAfibAlert(it.id)
                        nav.navigate(Routes.AFIB_ALERT)
                    },
                )
            }

            composable(Tab.Trends.route) {
                val trends by model.trends.collectAsState()
                val trendSpan by model.trendSpan.collectAsState()
                val trendCategory by model.trendCategory.collectAsState()
                TrendsScreen(
                    trends = trends,
                    span = trendSpan,
                    category = trendCategory,
                    onSpan = { model.showTrendSpan(it) },
                    onCategory = { model.showTrendCategory(it) },
                    onAddNote = { atMs, text -> model.addNote(atMs, text) },
                    onDeleteNote = { model.deleteNote(it) },
                )
            }

            composable(Tab.Watch.route) {
                WatchTab(
                    state = state,
                    nowMs = nowMs,
                    onWearPosition = { model.setWearPosition(it) },
                    onNotifications = {
                        settings.notifications = it
                        model.setNotifications(it)
                        WatchConnectionService.setNotifications(context, it)
                    },
                    onSync = { model.requestDeviceConfig(); model.requestRefresh() },
                    onReconnect = { WatchConnectionService.reconnect(context) },
                    onOpenBattery = {
                        model.showMetric(MetricStyle.Battery)
                        nav.navigate(Routes.METRIC)
                    },
                    onOpenNotificationRules = { nav.navigate(Routes.NOTIFICATION_RULES) },
                    onOpenUser = { nav.navigate(Routes.WATCH_USER) },
                    onOpenSensors = {
                        model.requestDeviceConfig()
                        nav.navigate(Routes.WATCH_SENSORS)
                    },
                    onOpenActivities = {
                        model.requestDeviceConfig()
                        nav.navigate(Routes.WATCH_ACTIVITIES)
                    },
                    onOpenScreens = {
                        model.requestScreens()
                        nav.navigate(Routes.WATCH_SCREENS)
                    },
                    debugContent = { if (BuildConfig.DEBUG) FlashDumpCard(model) },
                )
            }

            composable(Routes.NOTIFICATION_RULES) {
                NotificationRulesScreen(
                    rules = state.notificationRules,
                    onAdd = { nav.navigate(Routes.NEW_NOTIFICATION_RULE) },
                    onEdit = { nav.navigate(Routes.notificationRule(it)) },
                    onDelete = { model.deleteNotificationRule(it) },
                    onBack = { nav.popBackStack() },
                )
            }

            composable(Routes.NEW_NOTIFICATION_RULE) {
                val seen by WatchRepository.seenSenders.collectAsState()
                NotificationRuleScreen(
                    existing = null,
                    seenSenders = seen,
                    onSave = { model.addNotificationRule(it) },
                    onBack = { nav.popBackStack() },
                )
            }

            composable(
                Routes.NOTIFICATION_RULE,
                arguments = listOf(navArgument("id") { type = NavType.LongType }),
            ) { entry ->
                val id = entry.arguments!!.getLong("id")
                val rule = state.notificationRules.firstOrNull { it.id == id }
                if (rule == null) {
                    LaunchedEffect(id) { nav.popBackStack() }
                    return@composable
                }
                val seen by WatchRepository.seenSenders.collectAsState()
                NotificationRuleScreen(
                    existing = rule.spec,
                    seenSenders = seen,
                    onSave = { model.replaceNotificationRule(id, it) },
                    onBack = { nav.popBackStack() },
                )
            }

            composable(Routes.WATCH_USER) {
                WatchUserScreen(
                    user = state.snapshot?.user,
                    saveState = saving,
                    onApply = { birth, weight, height ->
                        model.applyUser(birth, weight, height)
                    },
                    onAcknowledge = { model.acknowledgeSave() },
                    onBack = { nav.popBackStack() },
                )
            }

            composable(Routes.WATCH_SENSORS) {
                WatchSensorsScreen(
                    features = state.features,
                    respiratoryScan = state.respiratoryScan,
                    saveState = saving,
                    onApply = { model.applyFeatures(it) },
                    onArmRespiratoryScan = { model.setRespiratoryScan(it) },
                    onAcknowledge = { model.acknowledgeSave() },
                    onBack = { nav.popBackStack() },
                )
            }

            composable(Routes.WATCH_ACTIVITIES) {
                WatchActivitiesScreen(
                    activities = state.activities,
                    menuKnown = state.activityMenuKnown,
                    saveState = saving,
                    onApply = { model.applyActivities(it) },
                    onAcknowledge = { model.acknowledgeSave() },
                    onBack = { nav.popBackStack() },
                )
            }

            composable(Routes.WATCH_SCREENS) {
                WatchScreensScreen(
                    screens = state.screens,
                    saveState = saving,
                    onReload = { model.requestScreens() },
                    onApply = { model.applyScreens(it) },
                    onAcknowledge = { model.acknowledgeSave() },
                    onBack = { nav.popBackStack() },
                )
            }

            composable(Routes.LIVE) {
                LiveWorkoutScreen(
                    state = state,
                    workout = state.snapshot?.activeWorkout,
                    window = state.hrWindow,
                    nowMs = nowMs,
                    restElapsedMs = elapsed,
                    resting = startedAt != null,
                    following = window == null,
                    onWindowChange = { model.zoom(it) },
                    onFollowLive = { model.followLive() },
                    onToggleRest = { model.toggleStopwatch() },
                    onStopWorkout = { model.stopWorkout() },
                    onBack = { nav.popBackStack() },
                )
            }

            composable(Routes.ACTIVITY) {
                ActivityDetailScreen(
                    state = state,
                    entry = selected,
                    window = state.hrWindow,
                    nowMs = nowMs,
                    totals = selectedTotals,
                    route = selectedRoute,
                    tiles = tileSource,
                    onWindowChange = { model.zoom(it) },
                    onDelete = { model.deleteActivity(it); nav.popBackStack() },
                    onTrim = { entry, endedAtMs -> model.trimActivity(entry, endedAtMs) },
                    onBack = { nav.popBackStack() },
                )
            }

            composable(Routes.METRIC) {
                MetricScreen(
                    style = metricStyle,
                    state = state,
                    series = metricSeries,
                    window = metricWindow,
                    nowMs = nowMs,
                    onWindowChange = { model.metricZoom(it) },
                    onRange = { model.metricRangeSpan(it) },
                    onSelectStyle = { model.showMetric(it) },
                    onOpenSession = { session ->
                        state.activityLog
                            .firstOrNull { it.startedAtMs == session.span.fromMs }
                            ?.let {
                                model.showActivity(it)
                                nav.navigate(Routes.ACTIVITY)
                            }
                    },
                    onBack = { nav.popBackStack() },
                )
            }

            composable(Routes.SLEEP) {
                SleepScreen(
                    night = night,
                    window = nightWindow ?: 0L..1L,
                    nowMs = nowMs,
                    onShift = { model.shiftNight(it) },
                    onBack = { nav.popBackStack() },
                )
            }

            composable(Routes.AFIB_ALERT) {
                AfibAlertScreen(
                    alert = afibAlert,
                    onOpenEcg = {
                        model.showEcg(it)
                        nav.navigate(Routes.ECG)
                    },
                    onBack = { nav.popBackStack() },
                )
            }

            composable(Routes.ECG) {
                EcgDetailScreen(
                    recording = ecg,
                    window = ecgWindow ?: 0L..1L,
                    onWindowChange = { model.ecgZoom(it) },
                    onBack = { nav.popBackStack() },
                )
            }

            composable(Routes.LIVE_ECG) {
                LiveEcgScreen(
                    millivolts = state.liveEcg,
                    samplingHz = LIVE_ECG_HZ,
                    recording = state.snapshot?.measuring == true,
                    window = liveWindow,
                    onWindowChange = { model.liveEcgZoom(it) },
                    onBack = { nav.popBackStack() },
                )
            }

            composable(Routes.SETTINGS) {
                val testNotification by model.testNotification.collectAsState()
                val listening by WatchRepository.listening.collectAsState()
                AppSettingsScreen(
                    listening = listening,
                    connected = state.link == LinkState.Ready,
                    testNotification = testNotification,
                    routes = rememberRouteSettings(),
                    onPostTestNotification = { model.postTestNotification() },
                    onDismissTestNotification = { model.dismissTestNotification() },
                    onUnpair = onUnpair,
                    onFactoryReset = onFactoryReset,
                    onBack = { nav.popBackStack() },
                )
            }
        }

        if (tab != null) {
            BottomNav(tab) { target -> if (target != tab) selectTab(target) }
        }
    }
}
