import { Injectable } from "@nestjs/common";
import type { TestingModule } from "@nestjs/core/testing";
import { helper } from "./helper";
export { other } from "lodash";

export const pure = helper + 1;
