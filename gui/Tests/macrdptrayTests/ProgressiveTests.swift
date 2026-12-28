import XCTest
@testable import macrdptray

extension VideoSettingsTests {
    func testMotionNeedsProgressiveAndRespectsRevert() {
        let controller = AppController()
        let model = SettingsModel(controller: controller, sample: [:])
        let motion = model.progressiveMotionBinding
        motion.wrappedValue = true
        XCTAssertFalse(model.isDirty)
        model.progressiveBinding.wrappedValue = true
        XCTAssertFalse(motion.wrappedValue)
        motion.wrappedValue = true
        XCTAssertEqual(model.draft, ["ENABLE_PROGRESSIVE": "1", "PROGRESSIVE_MOTION": "1"])
        model.progressiveBinding.wrappedValue = false
        XCTAssertFalse(motion.wrappedValue)
        motion.wrappedValue = false
        XCTAssertEqual(model.draft["PROGRESSIVE_MOTION"], "1")
        model.progressiveBinding.wrappedValue = true
        XCTAssertTrue(motion.wrappedValue)
        motion.wrappedValue = false
        XCTAssertTrue(model.progressiveEnabled)
        XCTAssertEqual(model.draft["PROGRESSIVE_MOTION"], "0")
        model.revert()
        XCTAssertFalse(model.progressiveEnabled)
        XCTAssertFalse(motion.wrappedValue)
        XCTAssertFalse(model.isDirty)
    }

    func testMotionPreferenceSurvivesIncompatibleFlags() {
        let controller = AppController()
        let model = SettingsModel(controller: controller, sample: [
            "ENABLE_PROGRESSIVE": "yes", "PROGRESSIVE_MOTION": "on",
        ])
        for flag in ["--no-h264", "--multi-monitor", "--capture-nv12", "--udp-migrate-egfx"] {
            model.setString("EXTRA_FLAGS", "--fps 30\t" + flag)
            XCTAssertFalse(model.progressiveEnabled, flag)
            XCTAssertFalse(model.progressiveMotionBinding.wrappedValue, flag)
            model.progressiveMotionBinding.wrappedValue = false
            XCTAssertEqual(model.draft["PROGRESSIVE_MOTION"], "on")
            model.setString("EXTRA_FLAGS", "--fps 30")
            XCTAssertTrue(model.progressiveMotionBinding.wrappedValue)
        }
    }

    func testOptInSurvivesTemporaryExclusion() {
        let controller = AppController()
        let model = SettingsModel(controller: controller, sample: ["ENABLE_UDP_MULTITRANSPORT": "1"])
        XCTAssertFalse(model.progressiveBinding.wrappedValue)
        model.progressiveBinding.wrappedValue = true
        XCTAssertTrue(model.progressiveBinding.wrappedValue)
        model.setBool("UDP_MIGRATE_EGFX", true)
        XCTAssertFalse(model.progressiveAllowed)
        XCTAssertFalse(model.progressiveBinding.wrappedValue)
        XCTAssertTrue(model.bool("ENABLE_PROGRESSIVE"))
        model.setBool("UDP_MIGRATE_EGFX", false)
        XCTAssertTrue(model.progressiveBinding.wrappedValue)
    }

    func testIncompatibleCaptureOptions() {
        let controller = AppController()
        for config in [["ENABLE_H264": "0"], ["MULTI_MONITOR": "1"], ["CAPTURE_NV12": "1"],
                       ["EXTRA_FLAGS": "--udp-migrate-egfx"]] {
            let model = SettingsModel(controller: controller, sample: config)
            XCTAssertFalse(model.progressiveAllowed)
        }
    }

    func testOptInUsesTheSameBooleanSpellingsAsTheServer() {
        let controller = AppController()
        for value in ["0", "off", "no", "false", "maybe", ""] {
            let model = SettingsModel(controller: controller, sample: ["ENABLE_PROGRESSIVE": value])
            XCTAssertFalse(model.progressiveBinding.wrappedValue, value)
        }
        let model = SettingsModel(controller: controller, sample: ["ENABLE_PROGRESSIVE": "Yes"])
        XCTAssertTrue(model.progressiveBinding.wrappedValue)
        model.setBool("ENABLE_H264", false)
        XCTAssertFalse(model.progressiveBinding.wrappedValue)
        model.progressiveBinding.wrappedValue = false
        XCTAssertTrue(model.bool("ENABLE_PROGRESSIVE"))
        model.setBool("ENABLE_H264", true)
        XCTAssertTrue(model.progressiveBinding.wrappedValue)
    }
}
